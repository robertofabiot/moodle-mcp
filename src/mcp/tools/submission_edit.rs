//! Edición de los archivos de una entrega, pensada para entregas grupales (beta).
//!
//! `mod_assign_save_submission` reemplaza el conjunto completo de archivos y no admite un control
//! de versión. Para no borrar lo que subió otro integrante, la herramienta compara la entrega al
//! empezar, justo antes de guardar y después de guardar, y aborta si cambió por el camino.

use crate::credentials::Credentials;
use crate::mcp::context::AppContext;
use crate::mcp::server::MoodleMcp;
use crate::mcp::tools::assignments::{
    parse_submission_status, AssignmentFile, AssignmentSubmissionStatus, SubmissionStatusResponse,
};
use crate::mcp::tools::extract_warnings;
use crate::moodle::error::MoodleError;
use crate::moodle::files::{authorize_file_url, sanitize_filename};
use crate::moodle::gate::Priority;
use crate::moodle::ids::resolve_module;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::tool_router;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;
use url::Url;

const BETA_NOTE: &str = "Función en beta: aún no se ha probado con una entrega grupal real. \
Revisa la entrega en Moodle después de usarla.";

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EditSubmissionFilesParams {
    /// ID del módulo de curso (cmid). Mutuamente excluyente con assignid.
    pub cmid: Option<i64>,
    /// ID de la instancia de la tarea (assignid). Mutuamente excluyente con cmid.
    pub assignid: Option<i64>,
    /// Rutas locales de los archivos a agregar. Un nombre que ya está en la entrega debe ir también en remove_files para reemplazarlo.
    #[serde(default)]
    pub add_files: Vec<String>,
    /// Nombres exactos de los archivos a quitar, tal como los lista get_assignment en submitted_files.
    #[serde(default)]
    pub remove_files: Vec<String>,
    /// El `timemodified` de la entrega que viste en get_assignment. Si la entrega cambió desde entonces, no se guarda nada.
    pub expected_timemodified: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct EditSubmissionFilesResult {
    pub beta: bool,
    pub note: &'static str,
    pub team: bool,
    pub kept: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    /// `true` si, tras guardar, la entrega tiene exactamente los archivos esperados.
    pub verified: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub status: AssignmentSubmissionStatus,
}

/// Archivos que se conservan, se agregan (ruta local y nombre final) y se quitan.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct EditPlan {
    pub keep: Vec<AssignmentFile>,
    pub add: Vec<(PathBuf, String)>,
    pub removed: Vec<String>,
}

impl EditPlan {
    #[cfg(test)]
    pub fn final_names(&self) -> BTreeSet<String> {
        self.keep
            .iter()
            .map(|f| f.filename.clone())
            .chain(self.add.iter().map(|(_, n)| n.clone()))
            .collect()
    }
}

/// Valida la edición pedida contra los archivos actuales sin tocar Moodle.
pub(crate) fn plan_edit(
    current: &[AssignmentFile],
    add_files: &[String],
    remove_files: &[String],
) -> Result<EditPlan, String> {
    if add_files.is_empty() && remove_files.is_empty() {
        return Err("Indica add_files o remove_files".into());
    }
    if let Some(f) = current.iter().find(|f| f.filepath.is_some()) {
        return Err(format!(
            "La entrega tiene archivos dentro de carpetas ({}{}); esta herramienta solo maneja archivos en la raíz. Edítala en Moodle.",
            f.filepath.as_deref().unwrap_or_default(),
            f.filename
        ));
    }
    let mut names = BTreeSet::new();
    for f in current {
        if !names.insert(f.filename.as_str()) {
            return Err(format!(
                "La entrega tiene dos archivos llamados {}; edítala en Moodle.",
                f.filename
            ));
        }
    }

    let mut removed = Vec::new();
    for name in remove_files {
        if !names.contains(name.as_str()) {
            let available: Vec<&str> = names.iter().copied().collect();
            return Err(format!(
                "No hay ningún archivo llamado {name} en la entrega. Archivos actuales: {}",
                if available.is_empty() {
                    "ninguno".to_string()
                } else {
                    available.join(", ")
                }
            ));
        }
        if !removed.contains(name) {
            removed.push(name.clone());
        }
    }

    let keep: Vec<AssignmentFile> = current
        .iter()
        .filter(|f| !removed.contains(&f.filename))
        .cloned()
        .collect();

    let mut add = Vec::new();
    for raw in add_files {
        let path = PathBuf::from(raw);
        if !path.is_file() {
            return Err(format!("El archivo no existe o no es válido: {raw}"));
        }
        let name = sanitize_filename(
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("archivo"),
        );
        if keep.iter().any(|f| f.filename == name) {
            return Err(format!(
                "La entrega ya tiene un archivo llamado {name}. Para reemplazarlo, inclúyelo también en remove_files."
            ));
        }
        if add.iter().any(|(_, n)| *n == name) {
            return Err(format!("Hay dos archivos nuevos con el nombre {name}"));
        }
        add.push((path, name));
    }

    Ok(EditPlan { keep, add, removed })
}

/// Huella de la entrega: fecha de modificación y archivos (nombre y tamaño).
pub(crate) fn fingerprint(
    raw: &SubmissionStatusResponse,
) -> (Option<i64>, Vec<(String, Option<i64>)>) {
    let Some(sub) = raw.effective() else {
        return (None, Vec::new());
    };
    let mut files: Vec<(String, Option<i64>)> = sub
        .files()
        .into_iter()
        .map(|f| (f.filename, f.filesize))
        .collect();
    files.sort();
    (sub.timemodified(), files)
}

impl AppContext {
    /// Nombre de un grupo del curso para el usuario actual; `None` si Moodle no lo da.
    pub(crate) async fn group_name(
        &self,
        creds: &Credentials,
        courseid: i64,
        groupid: i64,
    ) -> Option<String> {
        let request = serde_json::json!({ "courseid": courseid, "userid": creds.userid });
        let value = self
            .client
            .call_raw(
                &creds.token,
                "core_group_get_course_user_groups",
                request.as_object()?,
            )
            .await
            .ok()?;
        value
            .get("groups")?
            .as_array()?
            .iter()
            .find(|g| g.get("id").and_then(|v| v.as_i64()) == Some(groupid))?
            .get("name")?
            .as_str()
            .map(str::to_string)
    }

    async fn submission_status(
        &self,
        creds: &Credentials,
        instance: i64,
    ) -> Result<SubmissionStatusResponse, CallToolResult> {
        let instance_str = instance.to_string();
        let query = [
            ("wstoken", creds.token.as_str()),
            ("wsfunction", "mod_assign_get_submission_status"),
            ("moodlewsrestformat", "json"),
            ("assignid", instance_str.as_str()),
        ];
        match self
            .client
            .post_webservice(&query, Priority::Interactive)
            .await
        {
            Ok(r) => Ok(r),
            Err(MoodleError::InvalidToken) => Err(self.handle_invalid_token().await),
            Err(e) => Err(self.tool_error_from_moodle(&e, Some(creds))),
        }
    }

    async fn unused_draft_itemid(&self, creds: &Credentials) -> Result<i64, CallToolResult> {
        let empty = serde_json::Map::new();
        let value = match self
            .client
            .call_raw(&creds.token, "core_files_get_unused_draft_itemid", &empty)
            .await
        {
            Ok(v) => v,
            Err(MoodleError::InvalidToken) => return Err(self.handle_invalid_token().await),
            Err(e) => return Err(self.tool_error_from_moodle(&e, Some(creds))),
        };
        value
            .as_i64()
            .or_else(|| value.get("itemid").and_then(|v| v.as_i64()))
            .filter(|id| *id > 0)
            .ok_or_else(|| {
                self.tool_error(
                    "protocol",
                    "Moodle no devolvió un área de borrador",
                    None,
                    None,
                    None,
                    Some(creds),
                )
            })
    }
}

fn conflict_message(expected: Option<i64>, actual: Option<i64>) -> String {
    format!(
        "La entrega cambió mientras preparabas la edición (timemodified esperado {}, actual {}). No se guardó nada: vuelve a consultarla con get_assignment y repite la edición.",
        expected.map_or("ninguno".into(), |t| t.to_string()),
        actual.map_or("ninguno".into(), |t| t.to_string()),
    )
}

#[tool_router(router = submission_edit_router, vis = "pub(crate)")]
impl MoodleMcp {
    /// Agrega o quita archivos concretos de una entrega conservando los demás (beta).
    #[rmcp::tool(
        name = "edit_submission_files",
        description = "BETA. Agrega o quita archivos concretos de una entrega, individual o grupal, conservando el resto, incluidos los que subieron otros integrantes del grupo. Consulta antes get_assignment y pasa su timemodified en expected_timemodified: si la entrega cambió, no guarda nada. No envía a calificación.",
        annotations(destructive_hint = true)
    )]
    pub async fn edit_submission_files(
        &self,
        params: Parameters<EditSubmissionFilesParams>,
    ) -> CallToolResult {
        let params = params.0;
        let creds = match self.ctx.session().await {
            Ok(c) => c,
            Err(err) => return err,
        };
        let invalid = |msg: String| {
            self.ctx
                .tool_error("invalid_arguments", msg, None, None, None, Some(&creds))
        };

        let module_ref = match resolve_module(
            &self.ctx.client,
            &creds.token,
            "assign",
            params.cmid,
            params.assignid,
        )
        .await
        {
            Ok(m) => m,
            Err(MoodleError::InvalidArguments(msg)) => return invalid(msg),
            Err(MoodleError::InvalidToken) => return self.ctx.handle_invalid_token().await,
            Err(e) => return self.ctx.tool_error_from_moodle(&e, Some(&creds)),
        };

        // 1. Estado inicial.
        let before = match self
            .ctx
            .submission_status(&creds, module_ref.instance)
            .await
        {
            Ok(r) => r,
            Err(e) => return e,
        };
        if !before.canedit() {
            return self.ctx.tool_error(
                "not_editable",
                "Moodle no permite editar esta entrega ahora (canedit = false): puede estar enviada, bloqueada o fuera de plazo.",
                None,
                None,
                None,
                Some(&creds),
            );
        }
        let (before_time, _) = fingerprint(&before);
        if let Some(expected) = params.expected_timemodified {
            if before_time != Some(expected) {
                return self.ctx.tool_error(
                    "conflict",
                    conflict_message(Some(expected), before_time),
                    None,
                    None,
                    None,
                    Some(&creds),
                );
            }
        }

        let current = before.effective().map(|s| s.files()).unwrap_or_default();
        let plan = match plan_edit(&current, &params.add_files, &params.remove_files) {
            Ok(p) => p,
            Err(msg) => return invalid(msg),
        };

        // El texto en línea se reenvía tal cual para que guardar los archivos no lo borre.
        let onlinetext = before.effective().and_then(|s| s.onlinetext_html());
        if onlinetext
            .as_ref()
            .is_some_and(|(html, _)| html.contains("pluginfile.php"))
        {
            return self.ctx.tool_error(
                "unsupported",
                "La entrega tiene texto en línea con imágenes o archivos incrustados; edítala en Moodle para no perderlos.",
                None,
                None,
                None,
                Some(&creds),
            );
        }
        if plan.keep.is_empty() && plan.add.is_empty() && onlinetext.is_none() {
            return invalid(
                "La entrega quedaría vacía y Moodle no guarda entregas vacías. Para quitarla por completo, usa Moodle.".into(),
            );
        }

        let base_url = match Url::parse(self.ctx.client.base_url()) {
            Ok(u) => u,
            Err(e) => return invalid(format!("URL base de Moodle inválida: {e}")),
        };
        let temp_dir = match tempfile::tempdir() {
            Ok(td) => td,
            Err(e) => {
                return self.ctx.tool_error(
                    "io",
                    format!("Fallo al crear directorio temporal: {e}"),
                    None,
                    None,
                    None,
                    Some(&creds),
                )
            }
        };

        // 2. Descargar los archivos que se conservan, cada uno en su carpeta.
        let mut warnings = Vec::new();
        let mut upload_paths = Vec::new();
        for (i, file) in plan.keep.iter().enumerate() {
            let dir = temp_dir.path().join(i.to_string());
            if let Err(e) = std::fs::create_dir_all(&dir) {
                return self.ctx.tool_error(
                    "io",
                    format!("Fallo al preparar {}: {e}", file.filename),
                    None,
                    None,
                    None,
                    Some(&creds),
                );
            }
            let auth_url = match authorize_file_url(&base_url, &file.fileurl, &creds.token) {
                Ok(u) => u,
                Err(e) => return self.ctx.tool_error_from_moodle(&e, Some(&creds)),
            };
            let downloaded = match self
                .ctx
                .file_client
                .download(&auth_url, Some(dir.as_path()), temp_dir.path())
                .await
            {
                Ok(d) => d,
                Err(e) => return self.ctx.tool_error_from_moodle(&e, Some(&creds)),
            };
            if let Some(size) = file.filesize {
                if downloaded.size != size as u64 {
                    return self.ctx.tool_error(
                        "conflict",
                        format!(
                            "{} cambió de tamaño durante la descarga ({} → {} bytes). No se guardó nada: vuelve a consultar la entrega.",
                            file.filename, size, downloaded.size
                        ),
                        None,
                        None,
                        None,
                        Some(&creds),
                    );
                }
            }
            let name = sanitize_filename(&file.filename);
            if name != file.filename {
                warnings.push(format!("{} se volverá a subir como {name}", file.filename));
            }
            let target = dir.join(&name);
            if downloaded.path != target {
                if let Err(e) = std::fs::rename(&downloaded.path, &target) {
                    return self.ctx.tool_error(
                        "io",
                        format!("Fallo al preparar {}: {e}", file.filename),
                        None,
                        None,
                        None,
                        Some(&creds),
                    );
                }
            }
            upload_paths.push(target);
        }
        for (i, (path, name)) in plan.add.iter().enumerate() {
            // Copia con el nombre final para que coincida con lo validado.
            let dir = temp_dir.path().join(format!("nuevo-{i}"));
            let target = dir.join(name);
            if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::copy(path, &target))
            {
                return self.ctx.tool_error(
                    "io",
                    format!("Fallo al leer {}: {e}", path.display()),
                    None,
                    None,
                    None,
                    Some(&creds),
                );
            }
            upload_paths.push(target);
        }

        // 3. Subir el conjunto final a un área de borrador nueva.
        let files_itemid = if upload_paths.is_empty() {
            match self.ctx.unused_draft_itemid(&creds).await {
                Ok(id) => id,
                Err(e) => return e,
            }
        } else {
            let uploaded = match self
                .ctx
                .file_client
                .upload(&base_url, &creds.token, &upload_paths, None)
                .await
            {
                Ok(r) => r,
                Err(e) => return self.ctx.tool_error_from_moodle(&e, Some(&creds)),
            };
            let expected: BTreeSet<String> = upload_paths
                .iter()
                .filter_map(|p| p.file_name()?.to_str().map(str::to_string))
                .collect();
            let got: BTreeSet<String> = uploaded.files.iter().cloned().collect();
            if !got.is_empty() && got != expected {
                return self.ctx.tool_error(
                    "protocol",
                    format!(
                        "Moodle guardó el borrador con otros nombres ({}). No se modificó la entrega.",
                        got.into_iter().collect::<Vec<_>>().join(", ")
                    ),
                    None,
                    None,
                    None,
                    Some(&creds),
                );
            }
            uploaded.itemid
        };

        let text_itemid = match onlinetext {
            Some(_) => match self.ctx.unused_draft_itemid(&creds).await {
                Ok(id) => Some(id),
                Err(e) => return e,
            },
            None => None,
        };

        // 4. Comprobar justo antes de guardar que nadie cambió la entrega.
        let recheck = match self
            .ctx
            .submission_status(&creds, module_ref.instance)
            .await
        {
            Ok(r) => r,
            Err(e) => return e,
        };
        let now = fingerprint(&recheck);
        if now != fingerprint(&before) {
            return self.ctx.tool_error(
                "conflict",
                conflict_message(before_time, now.0),
                None,
                None,
                None,
                Some(&creds),
            );
        }
        if !recheck.canedit() {
            return self.ctx.tool_error(
                "not_editable",
                "La entrega dejó de ser editable mientras se preparaba. No se guardó nada.",
                None,
                None,
                None,
                Some(&creds),
            );
        }

        // 5. Guardar.
        let mut plugindata = serde_json::Map::new();
        plugindata.insert("files_filemanager".into(), serde_json::json!(files_itemid));
        if let (Some((html, format)), Some(itemid)) = (&onlinetext, text_itemid) {
            plugindata.insert(
                "onlinetext_editor".into(),
                serde_json::json!({ "text": html, "format": format, "itemid": itemid }),
            );
        }
        let mut save_params = serde_json::Map::new();
        save_params.insert(
            "assignmentid".into(),
            serde_json::json!(module_ref.instance),
        );
        save_params.insert("plugindata".into(), serde_json::Value::Object(plugindata));

        let save_resp = match self
            .ctx
            .write_client
            .call_raw(&creds.token, "mod_assign_save_submission", &save_params)
            .await
        {
            Ok(v) => v,
            Err(MoodleError::InvalidToken) => return self.ctx.handle_invalid_token().await,
            Err(e) => return self.ctx.tool_error_from_moodle(&e, Some(&creds)),
        };
        if let Some(msg) = extract_warnings(&save_resp) {
            return self
                .ctx
                .tool_error("api", msg, None, None, None, Some(&creds));
        }

        // 6. Verificar el resultado.
        let after = match self
            .ctx
            .submission_status(&creds, module_ref.instance)
            .await
        {
            Ok(r) => r,
            Err(e) => return e,
        };
        let final_names: BTreeSet<String> = upload_paths
            .iter()
            .filter_map(|p| p.file_name()?.to_str().map(str::to_string))
            .collect();
        let after_names: BTreeSet<String> = after
            .effective()
            .map(|s| s.files().into_iter().map(|f| f.filename).collect())
            .unwrap_or_default();
        let mut verified = after_names == final_names;
        if !verified {
            warnings.push(format!(
                "La entrega quedó con estos archivos: {}. Se esperaba: {}. Revísala en Moodle; otro integrante pudo guardar al mismo tiempo.",
                join_or_none(&after_names),
                join_or_none(&final_names)
            ));
        }
        if onlinetext.is_some()
            && after
                .effective()
                .and_then(|s| s.onlinetext_html())
                .is_none()
        {
            verified = false;
            warnings.push(
                "El texto en línea de la entrega quedó vacío después de guardar. Revísalo en Moodle.".into(),
            );
        }

        let result = EditSubmissionFilesResult {
            beta: true,
            note: BETA_NOTE,
            team: before.is_team(),
            kept: plan.keep.iter().map(|f| f.filename.clone()).collect(),
            added: plan.add.iter().map(|(_, n)| n.clone()).collect(),
            removed: plan.removed.clone(),
            verified,
            warnings,
            status: parse_submission_status(&after),
        };
        self.ctx
            .ok_json(&result, "edit_submission_files", Some(&creds))
    }
}

fn join_or_none(names: &BTreeSet<String>) -> String {
    if names.is_empty() {
        "ninguno".into()
    } else {
        names.iter().cloned().collect::<Vec<_>>().join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::Path;

    fn file(name: &str) -> AssignmentFile {
        AssignmentFile {
            filename: name.into(),
            fileurl: format!("https://moodle.test/pluginfile.php/1/{name}"),
            filesize: Some(10),
            mimetype: None,
            filepath: None,
            timemodified: None,
        }
    }

    fn local(dir: &Path, name: &str) -> String {
        let path = dir.join(name);
        std::fs::File::create(&path)
            .unwrap()
            .write_all(b"x")
            .unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn add_keeps_teammates_files() {
        let dir = tempfile::tempdir().unwrap();
        let current = [file("ana.pdf"), file("luis.docx")];
        let plan = plan_edit(&current, &[local(dir.path(), "mio.pdf")], &[]).unwrap();
        assert_eq!(plan.keep, current.to_vec());
        assert_eq!(
            plan.final_names().into_iter().collect::<Vec<_>>(),
            ["ana.pdf", "luis.docx", "mio.pdf"]
        );
    }

    #[test]
    fn remove_only_the_chosen_file() {
        let current = [file("ana.pdf"), file("luis.docx")];
        let plan = plan_edit(&current, &[], &["luis.docx".into()]).unwrap();
        assert_eq!(plan.keep, vec![file("ana.pdf")]);
        assert_eq!(plan.removed, vec!["luis.docx".to_string()]);
    }

    #[test]
    fn unknown_file_to_remove_is_rejected() {
        let err = plan_edit(&[file("ana.pdf")], &[], &["otro.pdf".into()]).unwrap_err();
        assert!(err.contains("ana.pdf"));
    }

    #[test]
    fn same_name_needs_explicit_replace() {
        let dir = tempfile::tempdir().unwrap();
        let path = local(dir.path(), "ana.pdf");
        assert!(plan_edit(&[file("ana.pdf")], std::slice::from_ref(&path), &[]).is_err());
        let plan = plan_edit(&[file("ana.pdf")], &[path], &["ana.pdf".into()]).unwrap();
        assert!(plan.keep.is_empty());
        assert_eq!(plan.add.len(), 1);
    }

    #[test]
    fn folders_and_empty_requests_are_rejected() {
        let mut nested = file("a.pdf");
        nested.filepath = Some("/anexos/".into());
        assert!(plan_edit(&[nested], &[], &["a.pdf".into()]).is_err());
        assert!(plan_edit(&[file("a.pdf")], &[], &[]).is_err());
    }
}
