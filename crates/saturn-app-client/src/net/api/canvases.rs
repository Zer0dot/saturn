//! List, create, rename and retire canvases, and wait for a new runtime to answer.

use std::future::Future;

use serde::Deserialize;

use super::{delete, get, post, put, BASE_URL};

/// One canvas as `GET /canvases` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Canvas {
    pub id: String,
    pub name: String,
    /// `""` for the default canvas, else `/c/{id}`.
    pub path: String,
    #[serde(default)]
    pub can_rename: bool,
    #[serde(default)]
    pub can_delete: bool,
    #[serde(default)]
    pub can_import_as_new: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreateCanvasError {
    /// 409 `canvas_limit`: the host is full.
    Limit,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenameCanvasError {
    InvalidName,
    Unavailable,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteCanvasError {
    AlreadyRetired,
    /// The request was not confirmed; retirement may already have started.
    Unconfirmed,
}

#[derive(Deserialize)]
struct Retirement {
    status: String,
}

pub async fn delete_canvas() -> Result<(), DeleteCanvasError> {
    let response = delete(&format!("{BASE_URL}/canvas"))
        .send()
        .await
        .map_err(|_| DeleteCanvasError::Unconfirmed)?;
    let status = response.status();
    if status == 410 {
        let code = response.json::<ApiError>().await.ok().map(|body| body.code);
        return Err(retirement_error(status, code.as_deref()));
    }
    let body = response
        .json::<Retirement>()
        .await
        .map_err(|_| DeleteCanvasError::Unconfirmed)?;
    confirmed_retirement(status, &body.status)
}

fn retirement_error(status: u16, code: Option<&str>) -> DeleteCanvasError {
    if status == 410 && code == Some("canvas_retired") {
        DeleteCanvasError::AlreadyRetired
    } else {
        DeleteCanvasError::Unconfirmed
    }
}

fn confirmed_retirement(status: u16, state: &str) -> Result<(), DeleteCanvasError> {
    if status == 202 && state == "retiring" {
        Ok(())
    } else {
        Err(DeleteCanvasError::Unconfirmed)
    }
}

#[derive(Deserialize)]
struct ApiError {
    #[serde(default)]
    code: String,
}

/// Probe spacing and count: a new canvas gets about a minute to boot.
const READY_PAUSE_MS: u32 = 500;
const READY_PROBES: u32 = 120;

pub async fn list_canvases() -> Result<Vec<Canvas>, String> {
    super::api_call(
        get(&format!("{BASE_URL}/canvases")),
        None,
        "list_canvases",
        false,
    )
    .await
}

pub async fn create_canvas(name: &str) -> Result<Canvas, CreateCanvasError> {
    let response = post(&format!("{BASE_URL}/canvases"))
        .json(&serde_json::json!({ "name": name }))
        .map_err(|_| CreateCanvasError::Failed)?
        .send()
        .await
        .map_err(|_| CreateCanvasError::Failed)?;
    if response.ok() {
        return response
            .json::<Canvas>()
            .await
            .map_err(|_| CreateCanvasError::Failed);
    }
    let code = response
        .json::<ApiError>()
        .await
        .map(|body| body.code)
        .unwrap_or_default();
    Err(create_error(response.status(), &code))
}

fn create_error(status: u16, code: &str) -> CreateCanvasError {
    if status == 409 && code == "canvas_limit" {
        CreateCanvasError::Limit
    } else {
        CreateCanvasError::Failed
    }
}

pub async fn rename_canvas(name: &str) -> Result<Canvas, RenameCanvasError> {
    let response = put(&format!("{BASE_URL}/canvas/name"))
        .json(&serde_json::json!({ "name": name }))
        .map_err(|_| RenameCanvasError::Failed)?
        .send()
        .await
        .map_err(|_| RenameCanvasError::Failed)?;
    if response.status() == 200 {
        return response.json().await.map_err(|_| RenameCanvasError::Failed);
    }
    let status = response.status();
    let code = if status == 400 {
        response.json::<ApiError>().await.ok().map(|body| body.code)
    } else {
        None
    };
    Err(rename_error(status, code.as_deref()))
}

fn rename_error(status: u16, code: Option<&str>) -> RenameCanvasError {
    match (status, code) {
        (400, Some("invalid_name")) => RenameCanvasError::InvalidName,
        (403 | 404, _) => RenameCanvasError::Unavailable,
        _ => RenameCanvasError::Failed,
    }
}

/// Whether the canvas at `path` answers `{path}/health` with 200. Until its
/// runtime is up the router answers 503, or 404 before it has registered it.
async fn canvas_answers(path: &str) -> bool {
    match get(&format!("{path}/health")).send().await {
        Ok(response) => response.status() == 200,
        Err(_) => false,
    }
}

/// Waits, bounded, for a new canvas at `path` to answer. `false` on timeout.
pub async fn wait_until_ready(path: &str) -> bool {
    probe_until(
        || canvas_answers(path),
        || gloo_timers::future::TimeoutFuture::new(READY_PAUSE_MS),
        READY_PROBES,
    )
    .await
}

async fn probe_until<P, S>(
    mut probe: impl FnMut() -> P,
    mut pause: impl FnMut() -> S,
    probes: u32,
) -> bool
where
    P: Future<Output = bool>,
    S: Future<Output = ()>,
{
    for attempt in 0..probes {
        if attempt > 0 {
            pause().await;
        }
        if probe().await {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::cell::Cell;

    #[test]
    fn only_a_full_host_is_reported_as_the_canvas_limit() {
        assert_eq!(create_error(409, "canvas_limit"), CreateCanvasError::Limit);
        for (status, code) in [
            (409, "name_exists"),
            (400, "invalid_name"),
            (403, "not_canvas_member"),
            (404, "canvases_unavailable"),
            (500, ""),
        ] {
            assert_eq!(create_error(status, code), CreateCanvasError::Failed);
        }
    }

    #[test]
    fn readiness_wait_stops_at_the_first_answer_or_after_its_bound() {
        let probes = Cell::new(0);
        let pauses = Cell::new(0);
        let ready_on_third = probe_until(
            || {
                probes.set(probes.get() + 1);
                std::future::ready(probes.get() == 3)
            },
            || {
                pauses.set(pauses.get() + 1);
                std::future::ready(())
            },
            READY_PROBES,
        );
        assert_eq!(ready_on_third.now_or_never(), Some(true));
        assert_eq!((probes.get(), pauses.get()), (3, 2));

        probes.set(0);
        pauses.set(0);
        let never = probe_until(
            || {
                probes.set(probes.get() + 1);
                std::future::ready(false)
            },
            || {
                pauses.set(pauses.get() + 1);
                std::future::ready(())
            },
            READY_PROBES,
        );
        assert_eq!(never.now_or_never(), Some(false));
        assert_eq!(
            (probes.get(), pauses.get()),
            (READY_PROBES, READY_PROBES - 1)
        );
    }

    #[test]
    fn listed_canvases_parse_with_extra_fields() {
        let listed: Vec<Canvas> = serde_json::from_str(
            r#"[{"id":"default","name":"Default","path":"","role":"owner","created_at":1},
                {"id":"r1","name":"Research","path":"/c/r1","role":"owner","created_at":2,"can_rename":true}]"#,
        )
        .unwrap();
        assert_eq!(listed[0].path, "");
        assert!(!listed[0].can_rename);
        assert_eq!(listed[1].name, "Research");
        assert!(listed[1].can_rename);
    }

    #[test]
    fn deletion_capability_is_opt_in_and_retirement_requires_its_exact_acknowledgement() {
        for (extra, expected) in [
            ("", false),
            (",\"can_delete\":false", false),
            (",\"can_delete\":true", true),
        ] {
            let row: Canvas = serde_json::from_str(&format!(
                r#"{{"id":"r1","name":"Research","path":"/c/r1"{extra}}}"#,
            ))
            .unwrap();
            assert_eq!(row.can_delete, expected);
        }
        assert_eq!(confirmed_retirement(202, "retiring"), Ok(()));
        assert_eq!(
            retirement_error(410, Some("canvas_retired")),
            DeleteCanvasError::AlreadyRetired
        );
        for (status, code) in [
            (410, None),
            (410, Some("other")),
            (403, Some("canvas_retired")),
            (404, None),
        ] {
            assert_eq!(
                retirement_error(status, code),
                DeleteCanvasError::Unconfirmed
            );
        }
        for (status, state) in [
            (200, "retiring"),
            (204, "retiring"),
            (403, "retiring"),
            (404, "retiring"),
            (409, "retiring"),
            (500, "retiring"),
            (202, "deleted"),
            (202, ""),
        ] {
            assert_eq!(
                confirmed_retirement(status, state),
                Err(DeleteCanvasError::Unconfirmed)
            );
        }
        assert!(
            serde_json::from_str::<Retirement>(r#"{"redirect":"https://example.invalid"}"#)
                .is_err()
        );
        let body: Retirement =
            serde_json::from_str(r#"{"status":"retiring","redirect":"https://example.invalid"}"#)
                .unwrap();
        assert_eq!(confirmed_retirement(202, &body.status), Ok(()));
    }

    #[test]
    fn rename_distinguishes_invalid_names_and_unavailable_authority() {
        assert_eq!(
            rename_error(400, Some("invalid_name")),
            RenameCanvasError::InvalidName
        );
        for status in [403, 404] {
            assert_eq!(rename_error(status, None), RenameCanvasError::Unavailable);
        }
        assert_eq!(rename_error(400, None), RenameCanvasError::Failed);
        assert_eq!(
            rename_error(500, Some("invalid_name")),
            RenameCanvasError::Failed
        );
    }
}
