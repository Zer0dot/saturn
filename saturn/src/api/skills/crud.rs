use super::{
    check_file, check_size, check_size_on_disk, invalid_frontmatter, require_enabled,
    skill_not_found, skills_root, SkillSummary,
};
use crate::api::{ApiError, AppState};
use crate::db;
use crate::events::{self, SystemEvent};
use crate::skills::{self, models::SaturnSidecar, storage::SkillSnapshot, storage::StorageError};
use axum::extract::{Multipart, Path, State};
use axum::http::StatusCode;
use axum::Json;
use base64::Engine;
use serde::Deserialize;
use std::path::{Path as FsPath, PathBuf};

#[derive(Deserialize)]
pub(super) struct CreateSkillRequest {
    name: String,
    description: String,
    body: String,
    when_to_use: Option<String>,
    argument_hint: Option<String>,
    allowed_tools: Option<Vec<String>>,
    model: Option<String>,
    effort: Option<String>,
    disable_model_invocation: Option<bool>,
    user_invocable: Option<bool>,
    /// Size + extension validated per `config.skills`.
    #[serde(default)]
    files: Vec<CreateSkillFile>,
}

#[derive(Deserialize)]
pub(super) struct CreateSkillFile {
    path: String,
    /// Base64 so binary files survive JSON.
    content_base64: String,
}

fn tools_value(tools: &[String]) -> Option<serde_norway::Value> {
    (!tools.is_empty()).then(|| {
        serde_norway::Value::Sequence(
            tools
                .iter()
                .map(|t| serde_norway::Value::String(t.clone()))
                .collect(),
        )
    })
}

pub(super) async fn create_skill(
    State(state): State<AppState>,
    Json(req): Json<CreateSkillRequest>,
) -> Result<(StatusCode, Json<SkillSummary>), ApiError> {
    require_enabled(&state)?;
    skills::validate::validate_skill_name(&req.name)
        .map_err(|e| ApiError::bad_request("invalid_name", e.to_string()))?;
    let fm = skills::models::Frontmatter {
        name: Some(req.name.clone()),
        description: Some(req.description.clone()),
        when_to_use: req.when_to_use.clone(),
        argument_hint: req.argument_hint.clone(),
        model: req.model.clone(),
        effort: req.effort.clone(),
        disable_model_invocation: req.disable_model_invocation,
        user_invocable: req.user_invocable,
        allowed_tools: req.allowed_tools.as_deref().and_then(tools_value),
        ..Default::default()
    };
    skills::validate::validate_frontmatter(&fm, Some(&req.name)).map_err(invalid_frontmatter)?;

    let root = skills_root(&state);
    skills::storage::ensure_root(&root)?;
    let lock = skills::storage::skill_lock(&root, &req.name);
    let _guard = lock.lock().await;
    if db::get_skill(&state.pool, &req.name).await?.is_some() {
        return Err(skill_name_taken());
    }

    let now = chrono::Utc::now().timestamp();
    let sidecar = SaturnSidecar {
        created_by_agent_id: None,
        created_at: now,
        updated_at: now,
        ..Default::default()
    };
    let skill_md = skills::storage::render_skill_md(&fm, &req.body)?;
    let sidecar_yaml = serde_norway::to_string(&sidecar).map_err(StorageError::from)?;
    let mut files = std::collections::BTreeMap::from([
        (PathBuf::from("SKILL.md"), skill_md.into_bytes()),
        (PathBuf::from("_saturn.yaml"), sidecar_yaml.into_bytes()),
    ]);
    for file in &req.files {
        check_file(
            &state,
            &file.path,
            skills::validate::validate_supporting_file_path,
        )?;
        let content = base64::engine::general_purpose::STANDARD
            .decode(&file.content_base64)
            .map_err(|e| {
                ApiError::bad_request("invalid_base64", format!("file {}: {}", file.path, e))
            })?;
        let path = FsPath::new(&file.path)
            .components()
            .filter(|component| !matches!(component, std::path::Component::CurDir))
            .collect::<PathBuf>();
        files.insert(path, content);
    }
    let total = files.values().fold(0u64, |total, content| {
        total.saturating_add(content.len() as u64)
    });
    check_size(&state, &req.name, total)?;
    let files: Vec<_> = files.into_iter().collect();
    let skill_row = skills::index::skill_row_from_parts(&req.name, &fm, &sidecar, &req.name, now);
    claim_and_write(&state, &root, &skill_row, &files).await?;
    Ok((StatusCode::CREATED, Json(SkillSummary::from(&skill_row))))
}

/// Claims the catalog name, writes the files, emits `SkillCreated`. The name
/// is unique across every canvas sharing the user store, so a losing claim
/// never touches the shared skills dir; a failed write releases the claim.
pub(super) async fn claim_and_write(
    state: &AppState,
    root: &FsPath,
    row: &db::Skill,
    files: &[(PathBuf, Vec<u8>)],
) -> Result<(), ApiError> {
    let canvas = &state.config.skills.canvas_id;
    if !db::claim_skill(&state.pool, row, canvas).await? {
        return Err(skill_name_taken());
    }
    if let Err(e) = skills::storage::write_new_skill_files_atomically(root, &row.name, files) {
        if let Err(release) = db::release_skill_claim(&state.pool, row, canvas).await {
            tracing::warn!(skill = %row.name, error = %release, "failed to release skill claim");
        }
        return Err(e.into());
    }
    events::emit(
        &state.events,
        SystemEvent::SkillCreated {
            agent_id: None,
            skill_name: row.name.clone(),
        },
    );
    Ok(())
}

/// 409 for a create whose name is already in the catalog (on any canvas).
pub(super) fn skill_name_taken() -> ApiError {
    ApiError::conflict(
        "skill_exists",
        "skill name already exists; use PUT /skills/{name} to update",
    )
}

/// `null` and a missing key both keep the stored value.
#[derive(Deserialize)]
pub(super) struct UpdateSkillRequest {
    description: Option<String>,
    body: Option<String>,
    when_to_use: Option<String>,
    argument_hint: Option<String>,
    allowed_tools: Option<Vec<String>>,
    model: Option<String>,
    effort: Option<String>,
    disable_model_invocation: Option<bool>,
    user_invocable: Option<bool>,
}

impl UpdateSkillRequest {
    fn apply(self, skill: &mut skills::models::ParsedSkill) {
        fn set<T>(stored: &mut Option<T>, sent: Option<T>) {
            if sent.is_some() {
                *stored = sent;
            }
        }
        let fm = &mut skill.frontmatter;
        set(&mut fm.description, self.description);
        set(&mut fm.when_to_use, self.when_to_use);
        set(&mut fm.argument_hint, self.argument_hint);
        set(&mut fm.model, self.model);
        set(&mut fm.effort, self.effort);
        set(
            &mut fm.disable_model_invocation,
            self.disable_model_invocation,
        );
        set(&mut fm.user_invocable, self.user_invocable);
        // An empty list clears the stored tools.
        if let Some(tools) = self.allowed_tools {
            fm.allowed_tools = tools_value(&tools);
        }
        if let Some(body) = self.body {
            skill.body = body;
        }
    }
}

pub(super) async fn update_skill(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(req): Json<UpdateSkillRequest>,
) -> Result<Json<SkillSummary>, ApiError> {
    require_enabled(&state)?;
    let root = skills_root(&state);
    let lock = skills::storage::skill_lock(&root, &name);
    let _guard = lock.lock().await;
    let existing_row = db::get_skill(&state.pool, &name)
        .await?
        .ok_or_else(skill_not_found)?;
    let raw = skills::storage::read_skill_md(&root, &name)?;
    let mut parsed = skills::parser::parse_skill_md(&raw).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "parse_error",
            format!("Existing SKILL.md unreadable: {}", e),
        )
    })?;

    req.apply(&mut parsed);
    skills::validate::validate_frontmatter(&parsed.frontmatter, Some(&name))
        .map_err(invalid_frontmatter)?;

    let mut sidecar = skills::storage::read_sidecar(&root, &name)
        .ok()
        .flatten()
        .unwrap_or(SaturnSidecar {
            created_by_agent_id: existing_row.created_by_agent_id.clone(),
            created_at: existing_row.created_at,
            updated_at: existing_row.updated_at,
            ..Default::default()
        });
    sidecar.updated_at = chrono::Utc::now().timestamp();
    let skill_md = skills::storage::render_skill_md(&parsed.frontmatter, &parsed.body)?;
    let sidecar_yaml = serde_norway::to_string(&sidecar).map_err(StorageError::from)?;
    let total = skills::storage::skill_total_size_after_update(
        &root,
        &name,
        &skill_md,
        &sidecar_yaml,
        &[],
    )?;
    check_size(&state, &name, total)?;
    let snapshot = SkillSnapshot::capture(&root, &name).map_err(StorageError::from)?;
    let updated = skills::index::skill_row_from_parts(
        &name,
        &parsed.frontmatter,
        &sidecar,
        &name,
        sidecar.updated_at,
    );
    let write = async {
        skills::storage::replace_skill(&root, &name, &skill_md, &sidecar_yaml)?;
        check_size_on_disk(&state, &name)?;
        db::upsert_skill(&state.pool, &updated).await?;
        Ok::<(), ApiError>(())
    };
    rollback_on_error(&root, &name, &snapshot, write.await)?;

    events::emit(
        &state.events,
        SystemEvent::SkillUpdated {
            agent_id: None,
            skill_name: name.clone(),
        },
    );
    Ok(Json(SkillSummary::from(&updated)))
}

pub(super) async fn delete_skill(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    require_enabled(&state)?;
    let root = skills_root(&state);
    let lock = skills::storage::skill_lock(&root, &name);
    let _guard = lock.lock().await;
    require_listed(&state, &name).await?;
    // Archive BEFORE the row drops so "in DB implies on disk" holds; ghost
    // rows (disk lost out-of-band) have nothing to archive and still delete.
    let archived = skills::storage::soft_delete_skill_if_present(&root, &name)?;
    if let Err(e) = db::delete_skill(&state.pool, &name).await {
        // No auto-restore from _archived/: surface it; the operator can move it back.
        let moved = archived.map_or("<no files on disk>".to_string(), |p| {
            p.display().to_string()
        });
        return Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "delete_index_failed",
            format!("Filesystem moved to {} but DB delete failed: {}", moved, e),
        ));
    }
    events::emit(
        &state.events,
        SystemEvent::SkillDeleted {
            agent_id: None,
            skill_name: name,
        },
    );
    Ok(StatusCode::NO_CONTENT)
}

/// 404 unless the catalog lists `name`; a failed lookup also reads as 404.
pub(super) async fn require_listed(state: &AppState, name: &str) -> Result<(), ApiError> {
    match db::get_skill(&state.pool, name).await {
        Ok(Some(_)) => Ok(()),
        _ => Err(skill_not_found()),
    }
}

pub(super) async fn add_supporting_file(
    State(state): State<AppState>,
    Path(name): Path<String>,
    mut multipart: Multipart,
) -> Result<StatusCode, ApiError> {
    require_enabled(&state)?;
    require_listed(&state, &name).await?;
    let mut rel_path: Option<String> = None;
    let mut content: Option<Vec<u8>> = None;
    while let Some(field) = multipart.next_field().await.map_err(|e| {
        ApiError::bad_request(
            "multipart_error",
            format!("Failed to parse multipart: {}", e),
        )
    })? {
        let field_name = field.name().unwrap_or("").to_string();
        match field_name.as_str() {
            "path" => {
                if let Ok(t) = field.text().await {
                    rel_path = Some(t);
                }
            }
            "content" => {
                if rel_path.is_none() {
                    rel_path = field.file_name().map(str::to_string);
                }
                if let Ok(b) = field.bytes().await {
                    content = Some(b.to_vec());
                }
            }
            _ => {}
        }
    }
    let Some(rel_path) = rel_path else {
        return Err(ApiError::bad_request(
            "missing_path",
            "Multipart requires either a `path` field or a `content` field with a filename",
        ));
    };
    let Some(content) = content else {
        return Err(ApiError::bad_request(
            "missing_content",
            "Multipart requires a `content` field",
        ));
    };
    check_file(
        &state,
        &rel_path,
        skills::validate::validate_supporting_file_path,
    )?;

    let root = skills_root(&state);
    let lock = skills::storage::skill_lock(&root, &name);
    let _guard = lock.lock().await;
    require_listed(&state, &name).await?;
    let total = skills::storage::skill_total_size_after_replacements(
        &root,
        &name,
        &[(&rel_path, &content)],
    )?;
    check_size(&state, &name, total)?;
    let snapshot = SkillSnapshot::capture(&root, &name).map_err(StorageError::from)?;
    let write = skills::storage::write_supporting_file(&root, &name, &rel_path, &content)
        .map_err(ApiError::from)
        .and_then(|()| check_size_on_disk(&state, &name));
    rollback_on_error(&root, &name, &snapshot, write)?;
    Ok(StatusCode::CREATED)
}

pub(super) async fn delete_supporting_file(
    State(state): State<AppState>,
    Path((name, file_path)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    require_enabled(&state)?;
    skills::validate::validate_supporting_file_path(&file_path)
        .map_err(|e| ApiError::bad_request("invalid_file_path", e.to_string()))?;
    let root = skills_root(&state);
    let lock = skills::storage::skill_lock(&root, &name);
    let _guard = lock.lock().await;
    skills::storage::delete_supporting_file(&root, &name, &file_path)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Restores `snapshot` when `result` failed; a failed restore becomes a 500.
fn rollback_on_error(
    root: &FsPath,
    name: &str,
    snapshot: &SkillSnapshot,
    result: Result<(), ApiError>,
) -> Result<(), ApiError> {
    let Err(error) = result else {
        return Ok(());
    };
    match snapshot.restore(root, name) {
        Ok(()) => Err(error),
        Err(restore) => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "rollback_failed",
            format!(
                "Mutation failed ({}); failed to restore skill: {restore}",
                error.status
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::UpdateSkillRequest;
    use crate::skills::models::ParsedSkill;
    use serde_json::{json, Value};

    const STORED: &str = "---\nname: demo\ndescription: d1\nwhen_to_use: w1\n\
        argument-hint: h1\nmodel: m1\neffort: low\ndisable-model-invocation: true\n\
        user-invocable: false\nallowed-tools:\n- Read\ncustom: kept\n---\nbody1\n";

    fn stored() -> ParsedSkill {
        crate::skills::parser::parse_skill_md(STORED).unwrap()
    }

    fn json_of(skill: &ParsedSkill) -> Value {
        json!({"fm": skill.frontmatter, "body": skill.body})
    }

    #[test]
    fn update_changes_only_the_fields_it_sends() {
        // (request, frontmatter key or "body", stored value after the update)
        for (request, field, after) in [
            (json!({"description": "x"}), "description", json!("x")),
            (json!({"when_to_use": "x"}), "when_to_use", json!("x")),
            (json!({"argument_hint": "x"}), "argument-hint", json!("x")),
            (json!({"model": "x"}), "model", json!("x")),
            (json!({"effort": "x"}), "effort", json!("x")),
            (
                json!({"disable_model_invocation": false}),
                "disable-model-invocation",
                json!(false),
            ),
            (
                json!({"user_invocable": true}),
                "user-invocable",
                json!(true),
            ),
            (
                json!({"allowed_tools": ["x"]}),
                "allowed-tools",
                json!(["x"]),
            ),
            (json!({"allowed_tools": []}), "allowed-tools", Value::Null),
            (json!({"body": "x"}), "body", json!("x")),
        ] {
            let mut skill = stored();
            let update: UpdateSkillRequest = serde_json::from_value(request.clone()).unwrap();
            update.apply(&mut skill);
            let mut expected = json_of(&stored());
            if field == "body" {
                expected["body"] = after;
            } else if after.is_null() {
                expected["fm"].as_object_mut().unwrap().remove(field);
            } else {
                expected["fm"][field] = after;
            }
            assert_eq!(json_of(&skill), expected, "{request}");
        }
    }

    #[test]
    fn update_null_keeps_like_a_missing_key() {
        let update: UpdateSkillRequest = serde_json::from_value(json!({
            "description": null,
            "body": null,
            "when_to_use": null,
            "argument_hint": null,
            "allowed_tools": null,
            "model": null,
            "effort": null,
            "disable_model_invocation": null,
            "user_invocable": null,
        }))
        .unwrap();
        let mut skill = stored();
        update.apply(&mut skill);
        assert_eq!(json_of(&skill), json_of(&stored()));
    }
}
