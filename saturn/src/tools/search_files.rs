//! Live workspace search. Ignore rules and directory listings use the same
//! pinned, policy-checked opens as content; never let a walker reopen paths.
use super::agent_fs::{open_search, with_agent_fs, OpenPolicy};
use super::{read_file, ToolContext, ToolResult};
use genai::chat::Tool;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::overrides::{Override, OverrideBuilder};
use regex::{Regex, RegexBuilder};
use rustix::fs::{Dir, FileType};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_FILE: u64 = 2 << 20;
const MAX_SCAN: u64 = 64 << 20;
const MAX_OUTPUT: usize = 16000;

pub fn tool() -> Tool {
    Tool::new("search_files").with_description(
        "Search workspace (tracked + untracked; skips hidden, links, .gitignore). Omit literal and regex to list. Reuse path + expected_hash for edits. next→cursor."
    ).with_schema(json!({"type":"object", "additionalProperties":false, "properties":{
        "root":{"type":"string","description":"Workspace directory (default .)"},
        "literal":{"type":"string"},"regex":{"type":"string"},
        "glob":{"type":"string"},
        "context":{"type":"integer","minimum":0,"maximum":8,"description":"Lines each side (2)"},
        "cursor":{"type":"integer","minimum":0}, "limit":{"type":"integer","minimum":1,"maximum":100}
    }}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    root: Option<PathBuf>,
    literal: Option<String>,
    regex: Option<String>,
    glob: Option<String>,
    context: Option<usize>,
    cursor: Option<usize>,
    limit: Option<usize>,
    _task_description: Option<String>,
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let query: Query = match serde_json::from_value(args.clone()) {
        Ok(q) => q,
        Err(e) => return ToolResult::Error(e.to_string()),
    };
    let workspace = read_file::resolve_path(ctx, "");
    let shared = ctx.shared_dir.map(Path::to_owned);
    let policy = OpenPolicy::of(ctx);
    let result = with_agent_fs(ctx.config.bash.user.as_deref(), move || {
        query.run(workspace, shared, policy)
    })
    .await;
    let mut page = match result {
        Ok(Ok(page)) => page,
        Err(e) | Ok(Err(e)) => return ToolResult::Error(e),
    };
    let mut tracked = std::collections::HashMap::new();
    for hit in &mut page.hits {
        let (Some(path), Some(hash)) = (hit["path"].as_str(), hit["expected_hash"].as_str()) else {
            continue;
        };
        let ok = if let Some(ok) = tracked.get(path) {
            *ok
        } else {
            let ok = crate::db::upsert_file_read(ctx.pool, ctx.agent_id, path, hash)
                .await
                .is_ok();
            tracked.insert(path.to_owned(), ok);
            ok
        };
        if !ok {
            hit.as_object_mut().unwrap().remove("expected_hash");
        }
    }
    ToolResult::Success(
        json!({"hits":page.hits,"next":page.next,"partial":page.partial || page.next.is_some(),"skipped":page.skipped}),
    )
}

#[derive(Default)]
struct Page {
    hits: Vec<Value>,
    next: Option<usize>,
    partial: bool,
    skipped: usize,
    bytes: usize,
}

struct Search {
    policy: OpenPolicy,
    pattern: Option<Regex>,
    glob: Override,
    ignores: Vec<Gitignore>,
    context: usize,
    cursor: usize,
    limit: usize,
    seen: usize,
    entries: usize,
    bytes: u64,
    deadline: Instant,
    page: Page,
}

impl Query {
    fn run(
        self,
        workspace: PathBuf,
        shared: Option<PathBuf>,
        policy: OpenPolicy,
    ) -> Result<Page, String> {
        let workspace = std::path::absolute(workspace).map_err(|e| e.to_string())?;
        let root = workspace.join(self.root.as_deref().unwrap_or(Path::new(".")));
        let base = [Some(&workspace), shared.as_ref()]
            .into_iter()
            .flatten()
            .find(|p| root.starts_with(p))
            .ok_or("root outside workspace")?;
        let relative = root.strip_prefix(base).unwrap();
        if root.components().any(|c| matches!(c, Component::ParentDir))
            || root.to_str().is_none()
            || relative.components().any(
                |c| !matches!(c, Component::Normal(n) if !n.as_encoded_bytes().starts_with(b".")),
            )
            || relative.components().count() > 48
        {
            return Err("Use a visible workspace directory without '..'".into());
        }
        let context = self.context.unwrap_or(2);
        let limit = self.limit.unwrap_or(50);
        if context > 8 || !(1..=100).contains(&limit) {
            return Err("context must be 0–8 and limit 1–100".into());
        }
        let pattern = match (self.literal, self.regex) {
            (None, None) => None,
            (Some(s), None) => Some(regex::escape(&s)),
            (None, Some(s)) => Some(s),
            _ => return Err("Supply only one of literal or regex".into()),
        }
        .map(|s| {
            if s.is_empty() || s.len() > 2048 {
                return Err("Expected 1–2048 pattern bytes".into());
            }
            RegexBuilder::new(&s)
                .size_limit(256 << 10)
                .dfa_size_limit(1 << 20)
                .build()
                .map_err(|e| e.to_string())
        })
        .transpose()?;
        // The matcher strips raw bytes; use exactly the walk’s path spelling.
        let mut glob_root = base.clone();
        glob_root.extend(relative.components());
        let mut glob = OverrideBuilder::new(glob_root);
        if let Some(g) = self.glob {
            if g.is_empty() || g.len() > 512 || g.starts_with(['!', '#']) {
                return Err("Invalid file glob".into());
            }
            glob.add(&g).map_err(|e| e.to_string())?;
        }
        let mut search = Search {
            policy,
            pattern,
            glob: glob.build().map_err(|e| e.to_string())?,
            ignores: vec![],
            context,
            cursor: self.cursor.unwrap_or(0),
            limit,
            seen: 0,
            entries: 0,
            bytes: 0,
            deadline: Instant::now() + Duration::from_secs(4),
            page: Page::default(),
        };
        let mut dir = base.clone();
        for component in relative.components() {
            search.load_ignore(&dir).map_err(|e| e.to_string())?;
            dir.push(component);
            if search.ignored(&dir, true) {
                return Err("root is ignored".into());
            }
        }
        search
            .walk(&dir, 0)
            .map_err(|e| format!("Cannot search directory: {e}"))?;
        Ok(search.page)
    }
}

impl Search {
    fn load_ignore(&mut self, dir: &Path) -> io::Result<()> {
        let file = match open_search(&dir.join(".gitignore"), &self.policy, false) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let mut text = String::new();
        let size = file.take(65537).read_to_string(&mut text)?;
        self.bytes += size as u64;
        if size > 65536 {
            return Err(io::Error::other("Oversized .gitignore"));
        }
        let mut builder = GitignoreBuilder::new(dir);
        for line in text.lines() {
            builder.add_line(None, line).map_err(io::Error::other)?;
        }
        self.ignores
            .push(builder.build().map_err(io::Error::other)?);
        Ok(())
    }

    fn ignored(&self, path: &Path, dir: bool) -> bool {
        self.ignores
            .iter()
            .rev()
            .map(|g| g.matched(path, dir))
            .find(|m| !m.is_none())
            .is_some_and(|m| m.is_ignore())
    }

    fn walk(&mut self, dir: &Path, depth: usize) -> io::Result<()> {
        let entries = Dir::new(open_search(dir, &self.policy, true)?)?;
        self.load_ignore(dir)?;
        let mut names = vec![];
        for item in entries {
            let entry = item?;
            self.entries += 1;
            if self.entries > 50000 || Instant::now() >= self.deadline {
                self.page.partial = true;
                return Ok(());
            }
            let Ok(name) = entry.file_name().to_str() else {
                self.page.skipped += 1;
                continue;
            };
            if !name.starts_with('.') {
                names.push((name.to_owned(), entry.file_type()));
            }
        }
        names.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (name, kind) in names {
            if self.page.next.is_some() || self.page.partial {
                break;
            }
            if Instant::now() >= self.deadline || self.bytes >= MAX_SCAN {
                self.page.partial = true;
                break;
            }
            let path = dir.join(name);
            let is_dir = kind == FileType::Directory;
            if self.ignored(&path, is_dir) {
                continue;
            }
            let result = match kind {
                FileType::Directory if depth < 48 => {
                    let n = self.ignores.len();
                    let result = self.walk(&path, depth + 1);
                    self.ignores.truncate(n);
                    result
                }
                FileType::RegularFile if self.glob.matched(&path, false).is_ignore() => continue,
                FileType::RegularFile => self.file(&path),
                _ => {
                    self.page.skipped += 1;
                    continue;
                }
            };
            if result.is_err() {
                self.page.skipped += 1;
            }
        }
        Ok(())
    }

    fn file(&mut self, path: &Path) -> io::Result<()> {
        let file = open_search(path, &self.policy, false)?;
        let Some(pattern) = &self.pattern else {
            self.page.add(
                json!({"path":path}),
                self.cursor,
                self.limit,
                &mut self.seen,
            );
            return Ok(());
        };
        if file.metadata()?.len() > MAX_FILE {
            self.page.skipped += 1;
            return Ok(());
        }
        let mut bytes = vec![];
        self.bytes += file.take(MAX_FILE + 1).read_to_end(&mut bytes)? as u64;
        if bytes.len() as u64 > MAX_FILE || bytes.contains(&0) {
            self.page.skipped += 1;
            return Ok(());
        }
        let text = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
        let lines: Vec<_> = text.split_inclusive('\n').collect();
        let mut hash = None;
        for (i, line) in lines.iter().enumerate() {
            if Instant::now() >= self.deadline {
                self.page.partial = true;
                break;
            }
            let line = line.strip_suffix('\n').unwrap_or(line);
            let Some(m) = pattern.find(line.strip_suffix('\r').unwrap_or(line)) else {
                continue;
            };
            if self.seen < self.cursor {
                self.seen += 1;
                continue;
            }
            let start = i.saturating_sub(self.context);
            let lines = &lines[start..lines.len().min(i + self.context + 1)];
            let mut hit = json!({"path":path,"line":i+1});
            if lines.iter().map(|s| s.len()).sum::<usize>() <= 1600 {
                hit["text"] = json!(lines.concat());
                hit["start_line"] = json!(start + 1);
                hit["expected_hash"] =
                    json!(hash.get_or_insert_with(|| read_file::sha256_hex(text)));
            } else {
                let a = line.floor_char_boundary(m.start().saturating_sub(200));
                let b = line.floor_char_boundary((m.start() + 600).min(line.len()));
                hit["text"] = json!(&line[a..b]);
                hit["truncated"] = json!(true);
            }
            self.page.add(hit, self.cursor, self.limit, &mut self.seen);
            if self.page.next.is_some() {
                break;
            }
        }
        Ok(())
    }
}

impl Page {
    fn add(&mut self, hit: Value, cursor: usize, limit: usize, seen: &mut usize) {
        *seen += 1;
        if *seen <= cursor {
            return;
        }
        let bytes = hit.to_string().len() + 1;
        if bytes > MAX_OUTPUT {
            self.skipped += 1;
            return;
        }
        if self.hits.len() >= limit || self.bytes + bytes > MAX_OUTPUT {
            self.next = Some(*seen - 1);
            return;
        }
        self.bytes += bytes;
        self.hits.push(hit);
    }
}
