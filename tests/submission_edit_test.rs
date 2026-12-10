mod common;

use common::start_server;
use rmcp::model::CallToolRequestParams;
use serde_json::json;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const T1: i64 = 1_795_459_851;

fn cmid_response() -> serde_json::Value {
    json!({"cm": {"id": 1048915, "instance": 81763, "course": 8200, "modname": "assign", "name": "Tarea 9"}})
}

/// Estado de una entrega grupal con los archivos y el texto indicados.
fn team_status(base: &str, timemodified: i64, files: &[&str], text: &str) -> serde_json::Value {
    let files: Vec<_> = files
        .iter()
        .map(|name| {
            json!({
                "filename": name,
                "filepath": "/",
                "filesize": 7,
                "fileurl": format!("{base}/pluginfile.php/9/assignsubmission_file/submission_files/1/{name}"),
                "timemodified": timemodified,
                "mimetype": "application/pdf"
            })
        })
        .collect();
    json!({
        "lastattempt": {
            "submission": {"id": 1, "status": "submitted", "timemodified": 0, "plugins": []},
            "teamsubmission": {
                "id": 2,
                "status": "submitted",
                "timemodified": timemodified,
                "groupid": 35208,
                "plugins": [
                    {"type": "file", "fileareas": [{"area": "submission_files", "files": files}]},
                    {"type": "onlinetext", "editorfields": [{"name": "onlinetext", "text": text, "format": 1}]}
                ]
            },
            "submissiongroup": 35208,
            "submissiongroupmemberswhoneedtosubmit": [],
            "canedit": true,
            "cansubmit": false
        }
    })
}

async fn mount_common(mock: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/webservice/rest/server.php"))
        .and(body_string_contains(
            "wsfunction=core_course_get_course_module",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(cmid_response()))
        .mount(mock)
        .await;
    Mock::given(method("GET"))
        .and(path(
            "/webservice/pluginfile.php/9/assignsubmission_file/submission_files/1/ana.pdf",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(b"ana-pdf".to_vec())
                .insert_header("content-type", "application/pdf")
                .insert_header("content-disposition", "attachment; filename=\"ana.pdf\""),
        )
        .mount(mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/webservice/rest/server.php"))
        .and(body_string_contains(
            "wsfunction=core_files_get_unused_draft_itemid",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"itemid": 555})))
        .mount(mock)
        .await;
}

/// Responde `first` las primeras `n` veces y luego `then`.
async fn mount_status_sequence(
    mock: &MockServer,
    first: serde_json::Value,
    n: u64,
    then: serde_json::Value,
) {
    Mock::given(method("POST"))
        .and(path("/webservice/rest/server.php"))
        .and(body_string_contains(
            "wsfunction=mod_assign_get_submission_status",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(first))
        .up_to_n_times(n)
        .with_priority(1)
        .mount(mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/webservice/rest/server.php"))
        .and(body_string_contains(
            "wsfunction=mod_assign_get_submission_status",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(then))
        .with_priority(2)
        .mount(mock)
        .await;
}

async fn call(mock: &MockServer, args: serde_json::Value) -> (bool, serde_json::Value) {
    let client = start_server(mock).await;
    let res = client
        .call_tool(
            CallToolRequestParams::new("edit_submission_files")
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .expect("call_tool edit_submission_files");
    let text = res.content[0].as_text().unwrap().text.clone();
    (
        res.is_error.unwrap_or(false),
        serde_json::from_str(&text).unwrap(),
    )
}

fn local_file(dir: &tempfile::TempDir, name: &str) -> String {
    let p = dir.path().join(name);
    std::fs::write(&p, b"mio").unwrap();
    p.to_string_lossy().into_owned()
}

#[tokio::test]
async fn test_edit_submission_files_is_destructive_and_beta() {
    let mock = MockServer::start().await;
    let client = start_server(&mock).await;
    let tools = client.list_all_tools().await.expect("list_all_tools");
    let tool = tools
        .iter()
        .find(|t| t.name == "edit_submission_files")
        .expect("edit_submission_files registrada");
    assert_eq!(
        tool.annotations.as_ref().and_then(|a| a.destructive_hint),
        Some(true)
    );
    assert!(tool
        .description
        .as_deref()
        .unwrap_or("")
        .starts_with("BETA"));
}

#[tokio::test]
async fn test_add_file_keeps_teammate_file_and_online_text() {
    let mock = MockServer::start().await;
    let base = mock.uri();
    mount_common(&mock).await;
    mount_status_sequence(
        &mock,
        team_status(&base, T1, &["ana.pdf"], "<p>Integrantes</p>"),
        2,
        team_status(
            &base,
            T1 + 60,
            &["ana.pdf", "mio.pdf"],
            "<p>Integrantes</p>",
        ),
    )
    .await;

    Mock::given(method("POST"))
        .and(path("/webservice/upload.php"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"itemid": 999888, "filename": "ana.pdf"},
            {"itemid": 999888, "filename": "mio.pdf"}
        ])))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/webservice/rest/server.php"))
        .and(body_string_contains(
            "wsfunction=mod_assign_save_submission",
        ))
        .and(body_string_contains(
            "plugindata%5Bfiles_filemanager%5D=999888",
        ))
        .and(body_string_contains(
            "plugindata%5Bonlinetext_editor%5D%5Btext%5D=%3Cp%3EIntegrantes%3C%2Fp%3E",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(1)
        .mount(&mock)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let (is_error, val) = call(
        &mock,
        json!({"cmid": 1048915, "add_files": [local_file(&dir, "mio.pdf")], "expected_timemodified": T1}),
    )
    .await;
    assert!(!is_error, "{val}");
    assert_eq!(val["beta"], json!(true));
    assert_eq!(val["team"], json!(true));
    assert_eq!(val["kept"], json!(["ana.pdf"]));
    assert_eq!(val["added"], json!(["mio.pdf"]));
    assert_eq!(val["verified"], json!(true));
    assert_eq!(val["status"]["team"]["groupid"], json!(35208));
}

#[tokio::test]
async fn test_remove_only_chosen_file() {
    let mock = MockServer::start().await;
    let base = mock.uri();
    mount_common(&mock).await;
    mount_status_sequence(
        &mock,
        team_status(&base, T1, &["ana.pdf", "luis.pdf"], ""),
        2,
        team_status(&base, T1 + 60, &["ana.pdf"], ""),
    )
    .await;

    Mock::given(method("GET"))
        .and(path(
            "/webservice/pluginfile.php/9/assignsubmission_file/submission_files/1/luis.pdf",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"luis".to_vec()))
        .expect(0)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/webservice/upload.php"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"itemid": 4242, "filename": "ana.pdf"}])),
        )
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/webservice/rest/server.php"))
        .and(body_string_contains(
            "wsfunction=mod_assign_save_submission",
        ))
        .and(body_string_contains(
            "plugindata%5Bfiles_filemanager%5D=4242",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(1)
        .mount(&mock)
        .await;

    let (is_error, val) = call(
        &mock,
        json!({"cmid": 1048915, "remove_files": ["luis.pdf"], "expected_timemodified": T1}),
    )
    .await;
    assert!(!is_error, "{val}");
    assert_eq!(val["removed"], json!(["luis.pdf"]));
    assert_eq!(val["kept"], json!(["ana.pdf"]));
    assert_eq!(val["verified"], json!(true));
}

#[tokio::test]
async fn test_change_before_save_aborts_without_saving() {
    let mock = MockServer::start().await;
    let base = mock.uri();
    mount_common(&mock).await;
    // Un compañero sube luis.pdf entre la lectura inicial y la comprobación previa al guardado.
    mount_status_sequence(
        &mock,
        team_status(&base, T1, &["ana.pdf"], ""),
        1,
        team_status(&base, T1 + 5, &["ana.pdf", "luis.pdf"], ""),
    )
    .await;

    Mock::given(method("POST"))
        .and(path("/webservice/upload.php"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"itemid": 1, "filename": "ana.pdf"},
            {"itemid": 1, "filename": "mio.pdf"}
        ])))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/webservice/rest/server.php"))
        .and(body_string_contains(
            "wsfunction=mod_assign_save_submission",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(0)
        .mount(&mock)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let (is_error, val) = call(
        &mock,
        json!({"cmid": 1048915, "add_files": [local_file(&dir, "mio.pdf")]}),
    )
    .await;
    assert!(is_error);
    assert_eq!(val["error"]["kind"], json!("conflict"));
}

#[tokio::test]
async fn test_stale_expected_timemodified_aborts_before_any_transfer() {
    let mock = MockServer::start().await;
    let base = mock.uri();
    mount_common(&mock).await;
    mount_status_sequence(
        &mock,
        team_status(&base, T1, &["ana.pdf"], ""),
        10,
        team_status(&base, T1, &["ana.pdf"], ""),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/webservice/upload.php"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(0)
        .mount(&mock)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let (is_error, val) = call(
        &mock,
        json!({"cmid": 1048915, "add_files": [local_file(&dir, "mio.pdf")], "expected_timemodified": T1 - 100}),
    )
    .await;
    assert!(is_error);
    assert_eq!(val["error"]["kind"], json!("conflict"));
}

#[tokio::test]
async fn test_online_text_with_embedded_files_is_refused() {
    let mock = MockServer::start().await;
    let base = mock.uri();
    mount_common(&mock).await;
    let html = format!("<img src=\"{base}/webservice/pluginfile.php/9/x.png\">");
    mount_status_sequence(
        &mock,
        team_status(&base, T1, &["ana.pdf"], &html),
        10,
        team_status(&base, T1, &["ana.pdf"], &html),
    )
    .await;

    let (is_error, val) = call(&mock, json!({"cmid": 1048915, "remove_files": ["ana.pdf"]})).await;
    assert!(is_error);
    assert_eq!(val["error"]["kind"], json!("unsupported"));
}
