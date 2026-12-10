use crate::mcp::server::MoodleMcp;
use crate::moodle::error::MoodleError;
use crate::moodle::gate::Priority;
use crate::moodle::ids::resolve_cmid;
use crate::moodle::submissions::strip_html_to_plain_text as strip_tags;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::tool_router;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;

/// Aviso fijo: Moodle solo expone el resumen de la app móvil, no el registro por sesión.
const ABSENCES_NOTE: &str = "Moodle no expone a la cuenta del estudiante el registro por fecha \
(presente, ausente, justificado), así que el número de faltas no está disponible. No lo deduzcas \
de los puntos: cada estado puede valer puntos distintos. Para ver el detalle, abre la actividad \
con moodle_open_in_browser.";

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetAttendanceParams {
    /// ID del curso. Si se omiten courseid y cmid, consulta todos los cursos activos.
    pub courseid: Option<i64>,
    /// ID del módulo de asistencia (cmid). Mutuamente excluyente con courseid.
    pub cmid: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct AttendanceReport {
    pub activities: Vec<AttendanceActivity>,
    /// Cursos consultados que no tienen una actividad de asistencia visible.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub courses_without_attendance: Vec<CourseRef>,
    /// Siempre `false`: el detalle por fecha y el conteo de faltas no están disponibles.
    pub absences_available: bool,
    pub note: &'static str,
}

#[derive(Debug, Serialize)]
pub struct CourseRef {
    pub courseid: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub course: Option<String>,
}

#[derive(Debug, Serialize, Default, PartialEq, Eq)]
pub struct AttendanceActivity {
    pub courseid: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub course: Option<String>,
    pub cmid: i64,
    pub name: String,
    /// Sesiones en las que el docente ya registró asistencia.
    pub sessions_taken: Option<i64>,
    /// Sesiones programadas en total, registradas o no.
    pub sessions_total: Option<i64>,
    /// Puntos obtenidos sobre los posibles en las sesiones registradas (ej. "52 / 52").
    pub points_taken: Option<String>,
    pub percentage_taken: Option<String>,
    pub percentage_all_sessions: Option<String>,
    pub max_possible_points: Option<String>,
    pub max_possible_percentage: Option<String>,
    /// Siempre `null`: Moodle no devuelve el conteo de faltas.
    pub absences: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

const NO_POINTS_NOTE: &str = "Los estados de esta asistencia no valen puntos (0 / 0), así que \
Moodle solo informa cuántas sesiones se registraron. Sus porcentajes serían 0 % sin significar \
inasistencia, por eso se omiten.";

/// Devuelve el máximo de una fracción "obtenidos / máximo" (ej. "52 / 62" → 62).
fn fraction_max(value: &str) -> Option<f64> {
    let (_, max) = value.split_once('/')?;
    max.trim().replace(',', ".").parse().ok()
}

/// Curso, nombre del curso y módulos de asistencia (cmid, nombre) a consultar.
type CourseTarget = (i64, Option<String>, Vec<(i64, String)>);

#[derive(Deserialize)]
struct MobileContentResponse {
    #[serde(default)]
    templates: Vec<MobileTemplate>,
}

#[derive(Deserialize)]
struct MobileTemplate {
    #[serde(default)]
    html: String,
}

#[derive(Deserialize)]
struct SectionRaw {
    #[serde(default)]
    modules: Vec<ModuleRaw>,
}

#[derive(Deserialize)]
struct ModuleRaw {
    id: i64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    modname: String,
    #[serde(default)]
    uservisible: Option<bool>,
}

/// Extrae las filas `plugin.mod_attendance.<clave>` → valor de la plantilla móvil de mod_attendance.
pub fn parse_attendance_summary(html: &str) -> HashMap<String, String> {
    let mut rows = HashMap::new();
    for row in html.split("<ion-row").skip(1) {
        let row = row.split("</ion-row>").next().unwrap_or(row);
        let Some(key_start) = row.find("plugin.mod_attendance.") else {
            continue;
        };
        let rest = &row[key_start + "plugin.mod_attendance.".len()..];
        let key: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let Some(last_col) = row.rsplit("<ion-col").next() else {
            continue;
        };
        let Some(gt) = last_col.find('>') else {
            continue;
        };
        let inner = &last_col[gt + 1..];
        let inner = inner.split("</ion-col>").next().unwrap_or(inner);
        let value = strip_tags(inner).trim().to_string();
        if !key.is_empty() && !value.is_empty() && !value.contains("plugin.mod_attendance.") {
            rows.insert(key, value);
        }
    }
    rows
}

/// Llena los campos del resumen. Omite `pointsallsessions`: el plugin muestra ahí un porcentaje
/// que no coincide con los puntos sobre todas las sesiones.
pub fn fill_activity(activity: &mut AttendanceActivity, rows: &HashMap<String, String>) {
    let int = |key: &str| rows.get(key).and_then(|v| v.trim().parse::<i64>().ok());
    let text = |key: &str| rows.get(key).cloned();
    activity.sessions_taken = int("sessionscompleted");
    activity.sessions_total = int("sessionstotal");
    activity.points_taken = text("pointssessionscompleted");
    activity.percentage_taken = text("percentagesessionscompleted");
    activity.percentage_all_sessions = text("percentageallsessions");
    activity.max_possible_points = text("maxpossiblepoints");
    activity.max_possible_percentage = text("maxpossiblepercentage");
    let no_points = [&activity.points_taken, &activity.max_possible_points]
        .iter()
        .all(|v| v.as_deref().and_then(fraction_max) == Some(0.0));
    if no_points {
        activity.points_taken = None;
        activity.percentage_taken = None;
        activity.percentage_all_sessions = None;
        activity.max_possible_points = None;
        activity.max_possible_percentage = None;
        activity.note = Some(NO_POINTS_NOTE);
    }
    if activity.sessions_taken.is_none() && activity.sessions_total.is_none() {
        activity.error = Some("Moodle no devolvió el resumen de asistencia".into());
    }
}

#[tool_router(router = attendance_router, vis = "pub(crate)")]
impl MoodleMcp {
    /// Consulta el resumen de asistencia del estudiante.
    #[rmcp::tool(
        name = "get_attendance",
        description = "Consulta el resumen de asistencia del estudiante por curso (sesiones registradas y totales, puntos y porcentajes). Moodle no expone el detalle por fecha ni el conteo de faltas: en ese caso absences es null, no cero. Sin parámetros revisa todos los cursos activos.",
        annotations(read_only_hint = true)
    )]
    pub async fn get_attendance(&self, params: Parameters<GetAttendanceParams>) -> CallToolResult {
        let creds = match self.ctx.session().await {
            Ok(c) => c,
            Err(err) => return err,
        };

        // (curso, nombre del curso) a revisar, o un único módulo ya resuelto.
        let mut targets: Vec<CourseTarget> = Vec::new();
        let mut without = Vec::new();

        match (params.0.courseid, params.0.cmid) {
            (Some(_), Some(_)) => {
                return self.ctx.tool_error(
                    "invalid_arguments",
                    "Indica courseid o cmid, no ambos",
                    None,
                    None,
                    None,
                    Some(&creds),
                );
            }
            (None, Some(cmid)) => {
                let module = match resolve_cmid(&self.ctx.client, &creds.token, cmid).await {
                    Ok(m) => m,
                    Err(MoodleError::InvalidToken) => return self.ctx.handle_invalid_token().await,
                    Err(e) => return self.ctx.tool_error_from_moodle(&e, Some(&creds)),
                };
                if module.modname != "attendance" {
                    return self.ctx.tool_error(
                        "invalid_arguments",
                        format!(
                            "El módulo {cmid} es de tipo '{}', no 'attendance'",
                            module.modname
                        ),
                        None,
                        None,
                        None,
                        Some(&creds),
                    );
                }
                targets.push((module.course, None, vec![(module.cmid, module.name)]));
            }
            (courseid, None) => {
                let courses: Vec<(i64, Option<String>)> = match courseid {
                    Some(id) => vec![(id, None)],
                    None => match self
                        .ctx
                        .client
                        .user_courses(&creds.token, creds.userid, Priority::Interactive)
                        .await
                    {
                        Ok(list) => list.into_iter().map(|c| (c.id, Some(c.fullname))).collect(),
                        Err(MoodleError::InvalidToken) => {
                            return self.ctx.handle_invalid_token().await
                        }
                        Err(e) => return self.ctx.tool_error_from_moodle(&e, Some(&creds)),
                    },
                };

                for (id, name) in courses {
                    let request = json!({
                        "courseid": id,
                        "options": [
                            {"name": "modname", "value": "attendance"},
                            {"name": "excludecontents", "value": "1"}
                        ]
                    });
                    let raw = match self
                        .ctx
                        .client
                        .call_raw(
                            &creds.token,
                            "core_course_get_contents",
                            request.as_object().expect("objeto JSON"),
                        )
                        .await
                    {
                        Ok(v) => v,
                        Err(MoodleError::InvalidToken) => {
                            return self.ctx.handle_invalid_token().await
                        }
                        Err(e) => return self.ctx.tool_error_from_moodle(&e, Some(&creds)),
                    };
                    let sections: Vec<SectionRaw> = match serde_json::from_value(raw) {
                        Ok(s) => s,
                        Err(e) => {
                            let err = MoodleError::Protocol(format!(
                                "Respuesta inesperada de core_course_get_contents: {e}"
                            ));
                            return self.ctx.tool_error_from_moodle(&err, Some(&creds));
                        }
                    };
                    let modules: Vec<(i64, String)> = sections
                        .into_iter()
                        .flat_map(|s| s.modules)
                        .filter(|m| m.modname == "attendance" && m.uservisible != Some(false))
                        .map(|m| (m.id, m.name))
                        .collect();
                    if modules.is_empty() {
                        without.push(CourseRef {
                            courseid: id,
                            course: name,
                        });
                    } else {
                        targets.push((id, name, modules));
                    }
                }
            }
        }

        let mut activities = Vec::new();
        for (courseid, course, modules) in targets {
            for (cmid, name) in modules {
                let mut activity = AttendanceActivity {
                    courseid,
                    course: course.clone(),
                    cmid,
                    name,
                    ..Default::default()
                };

                let request = json!({
                    "component": "mod_attendance",
                    "method": "mobile_view_activity",
                    "args": [
                        {"name": "cmid", "value": cmid.to_string()},
                        {"name": "courseid", "value": courseid.to_string()},
                        {"name": "userid", "value": creds.userid.to_string()}
                    ]
                });
                match self
                    .ctx
                    .client
                    .call_raw(
                        &creds.token,
                        "tool_mobile_get_content",
                        request.as_object().expect("objeto JSON"),
                    )
                    .await
                {
                    Ok(raw) => match serde_json::from_value::<MobileContentResponse>(raw) {
                        Ok(content) => {
                            let html: String =
                                content.templates.into_iter().map(|t| t.html).collect();
                            fill_activity(&mut activity, &parse_attendance_summary(&html));
                        }
                        Err(e) => {
                            activity.error = Some(format!("Respuesta inesperada de Moodle: {e}"))
                        }
                    },
                    Err(MoodleError::InvalidToken) => return self.ctx.handle_invalid_token().await,
                    Err(e) => activity.error = Some(e.to_string()),
                }
                activities.push(activity);
            }
        }

        let report = AttendanceReport {
            activities,
            courses_without_attendance: without,
            absences_available: false,
            note: ABSENCES_NOTE,
        };
        self.ctx.ok_json(&report, "get_attendance", Some(&creds))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!("../../../tests/fixtures/attendance_mobile_view.json");

    #[test]
    fn parses_mobile_summary() {
        let content: MobileContentResponse = serde_json::from_str(FIXTURE).unwrap();
        let rows = parse_attendance_summary(&content.templates[0].html);
        let mut activity = AttendanceActivity::default();
        fill_activity(&mut activity, &rows);

        assert_eq!(activity.sessions_taken, Some(26));
        assert_eq!(activity.sessions_total, Some(31));
        assert_eq!(activity.points_taken.as_deref(), Some("52 / 52"));
        assert_eq!(activity.percentage_taken.as_deref(), Some("100,0%"));
        assert_eq!(activity.percentage_all_sessions.as_deref(), Some("83,9%"));
        assert_eq!(activity.max_possible_points.as_deref(), Some("62 / 62"));
        assert_eq!(activity.max_possible_percentage.as_deref(), Some("100,0%"));
        assert_eq!(activity.absences, None);
        assert_eq!(activity.note, None);
        assert_eq!(activity.error, None);
    }

    #[test]
    fn zero_point_statuses_hide_misleading_percentages() {
        let rows: HashMap<String, String> = [
            ("sessionscompleted", "32"),
            ("sessionstotal", "32"),
            ("pointssessionscompleted", "0 / 0"),
            ("percentagesessionscompleted", "0,0%"),
            ("percentageallsessions", "0,0%"),
            ("maxpossiblepoints", "0 / 0"),
            ("maxpossiblepercentage", "0,0%"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let mut activity = AttendanceActivity::default();
        fill_activity(&mut activity, &rows);
        assert_eq!(activity.sessions_taken, Some(32));
        assert_eq!(activity.percentage_taken, None);
        assert_eq!(activity.percentage_all_sessions, None);
        assert_eq!(activity.points_taken, None);
        assert!(activity.note.is_some());
        assert_eq!(activity.absences, None);
    }

    #[test]
    fn empty_template_reports_error_not_zero() {
        let mut activity = AttendanceActivity::default();
        fill_activity(&mut activity, &parse_attendance_summary("<div></div>"));
        assert_eq!(activity.sessions_taken, None);
        assert!(activity.error.is_some());
    }
}
