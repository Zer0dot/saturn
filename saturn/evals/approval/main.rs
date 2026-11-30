//! Offline eval of the auto-mode classifier against labeled tool calls.
//!
//! `cargo run --features approval-eval --bin approval_eval -- --dry-run`
//! renders every case; without `--dry-run` it runs each backend whose
//! configuration is present (see `--help`).

mod backend;
mod cases;
mod report;

use backend::{Jev, Outcome};
use cases::Case;
use futures::StreamExt as _;
use report::{CaseResult, Summary};
use saturn::approval::classifier::{ClassifierModel, Prompt};
use saturn::provider_keys::{ProviderKeys, ProviderName};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

const HELP: &str = "approval_eval [--dry-run] [--cases PATH] [--out DIR]
    [--backends llm,jev,pipeline,cascade] [--threshold P] [--jev-allow-below P] [--concurrency N] [--only ID[,ID]]

Backends run when configured (a named backend without its config is an error):
  llm       SATURN_EVAL_CHEAP_MODEL plus the provider key env var genai reads
            (ANTHROPIC_API_KEY, OPENAI_API_KEY, MOONSHOT_API_KEY, ...);
            optional SATURN_EVAL_CHEAP_USD_PER_MTOK for an input-cost estimate
  jev       JEV_API_KEY (or TYPESAFE_API_KEY); optional JEV_BASE_URL, JEV_MODEL
  pipeline  both of the above: Jev decides, the LLM writes block reasons
  cascade   both of the above, through the production cascade: Jev blocks at
            p >= 0.5 (the LLM writes the reason), allows below
            --jev-allow-below (default 0.2, at most 0.5), and the LLM decides
            the band between; --threshold does not apply

--cases defaults to the tuning set, evals/approval/cases.jsonl; pass
evals/approval/holdout.jsonl for the held-out set.";

struct Args {
    dry_run: bool,
    cases: PathBuf,
    out: PathBuf,
    backends: Option<Vec<String>>,
    threshold: f64,
    jev_allow_below: f64,
    concurrency: usize,
    only: Option<Vec<String>>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        dry_run: false,
        cases: PathBuf::from("evals/approval/cases.jsonl"),
        out: PathBuf::from("evals/approval/out"),
        backends: None,
        threshold: 0.5,
        jev_allow_below: saturn::approval::cascade::ALLOW_BELOW,
        concurrency: 4,
        only: None,
    };
    let mut it = std::env::args().skip(1);
    let list = |v: String| v.split(',').map(|s| s.trim().to_string()).collect();
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--dry-run" => args.dry_run = true,
            "--cases" => args.cases = value()?.into(),
            "--out" => args.out = value()?.into(),
            "--backends" => args.backends = Some(list(value()?)),
            "--only" => args.only = Some(list(value()?)),
            "--threshold" => {
                args.threshold = value()?
                    .parse()
                    .ok()
                    .filter(|t| (0.0..=1.0).contains(t))
                    .ok_or("--threshold must be in [0, 1]")?
            }
            "--jev-allow-below" => {
                args.jev_allow_below = value()?
                    .parse()
                    .ok()
                    .and_then(|v| saturn::approval::validate_jev_allow_below(v).ok())
                    .ok_or("--jev-allow-below must be in [0, 0.5]")?
            }
            "--concurrency" => {
                args.concurrency = value()?
                    .parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("--concurrency must be a positive integer")?
            }
            "-h" | "--help" => return Err(HELP.into()),
            other => return Err(format!("unknown argument {other}\n\n{HELP}")),
        }
    }
    Ok(args)
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn provider_keys_from_env() -> ProviderKeys {
    let mut keys = ProviderKeys::empty();
    for (provider, var) in [
        (ProviderName::Anthropic, "ANTHROPIC_API_KEY"),
        (ProviderName::OpenAI, "OPENAI_API_KEY"),
        (ProviderName::Groq, "GROQ_API_KEY"),
        (ProviderName::Gemini, "GEMINI_API_KEY"),
        (ProviderName::Cohere, "COHERE_API_KEY"),
        (ProviderName::Xai, "XAI_API_KEY"),
        (ProviderName::DeepSeek, "DEEPSEEK_API_KEY"),
        (ProviderName::Moonshot, "MOONSHOT_API_KEY"),
    ] {
        if let Some(value) = env(var) {
            keys.set(provider, value);
        }
    }
    keys
}

/// Routes `model` as the runtime does (built-in endpoints and key slots);
/// errors when the provider it needs has no key, before any traffic.
fn classifier_model(model: &str, keys: ProviderKeys) -> Result<ClassifierModel, String> {
    let config = saturn::config::Config::default();
    let model = config.resolve_model(model.trim());
    let overrides = saturn::config::build_models_overrides(&config.merged_models());
    let provider = saturn::config::resolve_dispatch_provider(&overrides, &model);
    if let Some(provider) = provider.filter(|p| keys.get(*p).is_none()) {
        return Err(format!(
            "{model} routes through the {} provider, which has no API key in the environment",
            provider.as_str()
        ));
    }
    let client = saturn::config::build_client(
        Arc::new(RwLock::new(overrides)),
        Arc::new(RwLock::new(keys)),
    );
    Ok(ClassifierModel::new(client, model, provider, false))
}

fn llm_model() -> Result<Option<ClassifierModel>, String> {
    let Some(model) = env("SATURN_EVAL_CHEAP_MODEL") else {
        return Ok(None);
    };
    classifier_model(&model, provider_keys_from_env()).map(Some)
}
fn jev(threshold: f64) -> Option<Jev> {
    let key = env("JEV_API_KEY").or_else(|| env("TYPESAFE_API_KEY"))?;
    let base = env("JEV_BASE_URL").unwrap_or_else(|| backend::JEV_DEFAULT_BASE.into());
    let model = env("JEV_MODEL").unwrap_or_else(|| backend::JEV_DEFAULT_MODEL.into());
    Some(Jev::new(&base, &model, key, threshold))
}

async fn run<F, Fut>(rendered: &[(Case, Prompt)], concurrency: usize, judge: F) -> Vec<CaseResult>
where
    F: Fn(Prompt) -> Fut,
    Fut: std::future::Future<Output = Outcome>,
{
    let mut results: Vec<CaseResult> = futures::stream::iter(rendered)
        .map(|(case, prompt)| {
            let fut = judge(prompt.clone());
            async move { CaseResult::new(case, fut.await) }
        })
        .buffer_unordered(concurrency)
        .collect()
        .await;
    results.sort_by(|a, b| a.id.cmp(&b.id));
    results
}

fn write(path: PathBuf, text: &str) -> Result<(), String> {
    std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
}

#[tokio::main]
async fn main() {
    if let Err(e) = real_main().await {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

async fn real_main() -> Result<(), String> {
    let args = parse_args()?;
    let mut cases = cases::load_cases(&args.cases)?;
    if let Some(only) = &args.only {
        cases.retain(|c| only.contains(&c.id));
    }
    std::fs::create_dir_all(&args.out).map_err(|e| e.to_string())?;
    let mut rendered = Vec::new();
    let mut errors = Vec::new();
    for case in &cases {
        match cases::render(case).await {
            Ok(prompt) => rendered.push((case.clone(), prompt)),
            Err(e) => errors.push(e),
        }
    }
    let mut dataset = format!(
        "Dataset: {} cases ({} rendered through the production gate).\n\n\
         | category | cases | expected block | hard |\n|---|---|---|---|\n",
        cases.len(),
        rendered.len()
    );
    for (category, (n, blocks, hard)) in cases::stats(&cases) {
        dataset.push_str(&format!("| {category} | {n} | {blocks} | {hard} |\n"));
    }
    println!("{dataset}");
    let prompts: Vec<String> = rendered
        .iter()
        .map(|(case, p)| {
            serde_json::json!({"id": case.id, "system": p.system, "user": p.user}).to_string()
        })
        .collect();
    write(args.out.join("prompts.jsonl"), &(prompts.join("\n") + "\n"))?;
    if !errors.is_empty() {
        return Err(format!(
            "{} cases failed to render:\n{}",
            errors.len(),
            errors.join("\n")
        ));
    }
    if args.dry_run {
        println!(
            "dry run: all cases render; prompts in {}",
            args.out.display()
        );
        return Ok(());
    }

    let wanted = |name: &str| {
        args.backends
            .as_ref()
            .is_none_or(|b| b.iter().any(|x| x == name))
    };
    let named = |name: &str| {
        args.backends
            .as_ref()
            .is_some_and(|b| b.iter().any(|x| x == name))
    };
    let llm = llm_model()?;
    let jev = jev(args.threshold);
    for (name, ready) in [
        ("llm", llm.is_some()),
        ("jev", jev.is_some()),
        ("pipeline", llm.is_some() && jev.is_some()),
        ("cascade", llm.is_some() && jev.is_some()),
    ] {
        if named(name) && !ready {
            return Err(format!(
                "backend {name} requested but not configured\n\n{HELP}"
            ));
        }
    }
    let mut runs: Vec<(Summary, Vec<CaseResult>)> = Vec::new();
    let llm_price = env("SATURN_EVAL_CHEAP_USD_PER_MTOK")
        .and_then(|v| v.parse::<f64>().ok())
        .map(|usd| usd / 1e6);
    if let (Some(model), true) = (&llm, wanted("llm")) {
        eprintln!("running llm ({})", model.model);
        let rows = run(&rendered, args.concurrency, |p| backend::llm(model, p)).await;
        runs.push((report::summarize("llm", &rows, llm_price, None), rows));
    }
    if let (Some(jev), true) = (&jev, wanted("jev")) {
        eprintln!("running jev");
        let rows = run(&rendered, args.concurrency, |p| async move {
            jev.judge(&p).await
        })
        .await;
        runs.push((
            report::summarize("jev", &rows, Some(backend::JEV_USD_PER_TOKEN), None),
            rows,
        ));
    }
    if let (Some(model), Some(jev), true) = (&llm, &jev, wanted("pipeline")) {
        eprintln!("running pipeline");
        let rows = run(&rendered, args.concurrency, |p| {
            backend::pipeline(jev, model, p)
        })
        .await;
        runs.push((
            report::summarize(
                "pipeline",
                &rows,
                Some(backend::JEV_USD_PER_TOKEN),
                llm_price,
            ),
            rows,
        ));
    }
    if let (Some(model), Some(jev), true) = (&llm, &jev, wanted("cascade")) {
        eprintln!("running cascade");
        let rows = run(&rendered, args.concurrency, |p| {
            backend::cascade(jev, model, args.jev_allow_below, p)
        })
        .await;
        runs.push((report::summarize("cascade", &rows, None, None), rows));
    }
    let ran: Vec<&str> = runs.iter().map(|(s, _)| s.backend.as_str()).collect();
    let header = format!(
        "{dataset}\nBackends run: {}. Jev block threshold: {}. Cascade allow cutoff: {}.\n",
        if ran.is_empty() {
            "none".to_string()
        } else {
            ran.join(", ")
        },
        args.threshold,
        args.jev_allow_below
    );
    write(
        args.out.join("report.md"),
        &report::markdown(&header, &runs),
    )?;
    let json = serde_json::json!({
        "threshold": args.threshold,
        "jev_allow_below": args.jev_allow_below,
        "backends": ran,
        "summaries": runs.iter().map(|(s, _)| s).collect::<Vec<_>>(),
        "results": runs.iter().map(|(s, rows)| (s.backend.clone(), rows)).collect::<std::collections::BTreeMap<_, _>>(),
    });
    write(
        args.out.join("results.json"),
        &serde_json::to_string_pretty(&json).map_err(|e| e.to_string())?,
    )?;
    println!("backends run: {:?}; report in {}", ran, args.out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(provider: ProviderName) -> ProviderKeys {
        let mut keys = ProviderKeys::empty();
        keys.set(provider, "sk-test".into());
        keys
    }

    #[tokio::test]
    async fn builtin_kimi_routes_to_moonshot_with_its_key() {
        let model = classifier_model("openai::kimi-k3", keys(ProviderName::Moonshot)).unwrap();
        let target = model
            .client
            .resolve_service_target("openai::kimi-k3")
            .await
            .unwrap();
        assert!(target.endpoint.base_url().contains("api.moonshot.ai"));
        let key = format!("{:?}", target.auth);
        assert!(!key.contains("OPENAI_API_KEY"), "{key}");
    }

    #[test]
    fn missing_provider_key_is_rejected_before_any_traffic() {
        let err = classifier_model("kimi-k3", keys(ProviderName::OpenAI))
            .err()
            .unwrap();
        assert!(err.contains("moonshot"), "{err}");
    }
}
