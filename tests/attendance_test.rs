mod common;

use common::start_server;
use rmcp::model::CallToolRequestParams;
use serde_json::json;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const FIXTURE_MOBILE_VIEW: &str = include_str!("fixtures/attendance_mobile_view.json");

async fn call(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    args: serde_json::Value,
) -> (bool, serde_json::Value) {
    let res = client
        .call_tool(
            CallToolRequestParams::new("get_attendance")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .expect("call_tool get_attendance");
    let text = res.content[0].as_text().unwrap().text.clone();
    (
        res.is_error.unwrap_or(false),
        serde_json::from_str(&text).unwrap(),
    )
}

#[tokio::test]
async fn test_get_attendance_is_read_only() {
    let mock = MockServer::start().await;
    let client = start_server(&mock).await;
    let tools = client.list_all_tools().await.expect("list_all_tools");
    let tool = tools
        .iter()
        .find(|t| t.name == "get_attendance")
        .expect("get_attendance registrada");
    assert_eq!(
        tool.annotations.as_ref().and_then(|a| a.read_only_hint),
        Some(true)
    );
}

#[tokio::test]
async fn test_get_attendance_by_course_reports_summary_and_null_absences() {
    let mock = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/webservice/rest/server.php"))
        .and(body_string_contains("wsfunction=core_course_get_contents"))
        .and(body_string_contains("courseid=6445"))
        .and(body_string_contains("value%5D=attendance"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": 1, "name": "Presentación", "modules": [
                {"id": 653920, "instance": 7393, "name": "Asistencia", "modname": "attendance", "uservisible": true}
            ]},
            {"id": 2, "name": "S1", "modules": []}
        ])))
        .expect(1)
        .mount(&mock)
        .await;

    Mock::given(method("POST"))
        .and(path("/webservice/rest/server.php"))
        .and(body_string_contains("wsfunction=tool_mobile_get_content"))
        .and(body_string_contains("component=mod_attendance"))
        .and(body_string_contains("method=mobile_view_activity"))
        .and(body_string_contains("value%5D=653920"))
        .and(body_string_contains("value%5D=10001"))
        .respond_with(ResponseTemplate::new(200).set_body_string(FIXTURE_MOBILE_VIEW))
        .expect(1)
        .mount(&mock)
        .await;

    let client = start_server(&mock).await;
    let (is_error, val) = call(&client, json!({"courseid": 6445})).await;
    assert!(!is_error, "{val}");

    assert_eq!(val["absences_available"], json!(false));
    let activity = &val["activities"][0];
    assert_eq!(activity["cmid"], json!(653920));
    assert_eq!(activity["sessions_taken"], json!(26));
    assert_eq!(activity["sessions_total"], json!(31));
    assert_eq!(activity["percentage_all_sessions"], json!("83,9%"));
    assert!(activity["absences"].is_null());
}

#[tokio::test]
async fn test_get_attendance_course_without_activity_is_listed() {
    let mock = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/webservice/rest/server.php"))
        .and(body_string_contains("wsfunction=core_course_get_contents"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": 1, "name": "General", "modules": []}
        ])))
        .mount(&mock)
        .await;

    let client = start_server(&mock).await;
    let (is_error, val) = call(&client, json!({"courseid": 77})).await;
    assert!(!is_error, "{val}");
    assert_eq!(val["activities"], json!([]));
    assert_eq!(val["courses_without_attendance"][0]["courseid"], json!(77));
}

#[tokio::test]
async fn test_get_attendance_mobile_error_is_reported_not_zero() {
    let mock = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/webservice/rest/server.php"))
        .and(body_string_contains("wsfunction=core_course_get_contents"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": 1, "name": "General", "modules": [
                {"id": 5, "name": "Asistencia", "modname": "attendance"}
            ]}
        ])))
        .mount(&mock)
        .await;

    Mock::given(method("POST"))
        .and(path("/webservice/rest/server.php"))
        .and(body_string_contains("wsfunction=tool_mobile_get_content"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "exception": "moodle_exception",
            "errorcode": "nopermissions",
            "message": "Sin permisos"
        })))
        .mount(&mock)
        .await;

    let client = start_server(&mock).await;
    let (is_error, val) = call(&client, json!({"courseid": 9})).await;
    assert!(!is_error, "{val}");
    let activity = &val["activities"][0];
    assert!(activity["sessions_taken"].is_null());
    assert!(activity["absences"].is_null());
    assert!(activity["error"].is_string());
}

#[tokio::test]
async fn test_get_attendance_rejects_both_ids() {
    let mock = MockServer::start().await;
    let client = start_server(&mock).await;
    let (is_error, val) = call(&client, json!({"courseid": 1, "cmid": 2})).await;
    assert!(is_error);
    assert_eq!(val["error"]["kind"], json!("invalid_arguments"));
}
