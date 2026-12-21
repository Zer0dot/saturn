//! List, create, rename and retire canvases, and wait for a new runtime to answer.

use std::future::Future;

use serde::Deserialize;

use super::{delete, get, post, put, ApiError, Call};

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
    match delete("canvas").send("delete_canvas").await {
        Ok(response) => {
            let body = response
                .json::<Retirement>()
                .await
                .map_err(|_| DeleteCanvasError::Unconfirmed)?;
            confirmed_retirement(response.status(), &body.status)
        }
        Err(e) => Err(retirement_error(e.status().unwrap_or(0), &e.code())),
    }
}

fn retirement_error(status: u16, code: &str) -> DeleteCanvasError {
    if status == 410 && code == "canvas_retired" {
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

/// Probe spacing and count: a new canvas gets about a minute to boot.
const READY_PAUSE_MS: u32 = 500;
const READY_PROBES: u32 = 120;

pub async fn list_canvases() -> Result<Vec<Canvas>, String> {
    get("canvases").json("list_canvases").await
}

pub async fn create_canvas(name: &str) -> Result<Canvas, CreateCanvasError> {
    let created = post("canvases")
        .body(serde_json::json!({ "name": name }))
        .json::<Canvas, ApiError>("create_canvas")
        .await;
    created.map_err(|e| create_error(e.status().unwrap_or(0), &e.code()))
}

fn create_error(status: u16, code: &str) -> CreateCanvasError {
    if status == 409 && code == "canvas_limit" {
        CreateCanvasError::Limit
    } else {
        CreateCanvasError::Failed
    }
}

pub async fn rename_canvas(name: &str) -> Result<Canvas, RenameCanvasError> {
    let renamed = put("canvas/name")
        .body(serde_json::json!({ "name": name }))
        .accept(200..=200)
        .json::<Canvas, ApiError>("rename_canvas")
        .await;
    renamed.map_err(|e| rename_error(e.status().unwrap_or(0), &e.code()))
}

fn rename_error(status: u16, code: &str) -> RenameCanvasError {
    match (status, code) {
        (400, "invalid_name") => RenameCanvasError::InvalidName,
        (403 | 404, _) => RenameCanvasError::Unavailable,
        _ => RenameCanvasError::Failed,
    }
}

/// Whether the canvas at `path` answers `{path}/health` with 200. Until its
/// runtime is up the router answers 503, or 404 before it has registered it.
async fn canvas_answers(path: &str) -> bool {
    let health = Call::new(gloo_net::http::Request::get(&format!("{path}/health")));
    health.status().await == Some(200)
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
        let wait = |ready_on: u32| {
            let (probes, pauses) = (Cell::new(0), Cell::new(0));
            let probe = || {
                probes.set(probes.get() + 1);
                std::future::ready(probes.get() == ready_on)
            };
            let pause = || {
                pauses.set(pauses.get() + 1);
                std::future::ready(())
            };
            let ready = probe_until(probe, pause, READY_PROBES).now_or_never();
            (ready, probes.get(), pauses.get())
        };
        assert_eq!(wait(3), (Some(true), 3, 2));
        assert_eq!(wait(0), (Some(false), READY_PROBES, READY_PROBES - 1));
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
            retirement_error(410, "canvas_retired"),
            DeleteCanvasError::AlreadyRetired
        );
        for (status, code) in [
            (410, ""),
            (410, "other"),
            (403, "canvas_retired"),
            (404, ""),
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
            rename_error(400, "invalid_name"),
            RenameCanvasError::InvalidName
        );
        for status in [403, 404] {
            assert_eq!(rename_error(status, ""), RenameCanvasError::Unavailable);
        }
        assert_eq!(rename_error(400, ""), RenameCanvasError::Failed);
        assert_eq!(rename_error(500, "invalid_name"), RenameCanvasError::Failed);
    }
}
