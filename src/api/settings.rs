use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::json;

use crate::{
    app::App,
    http_types::{Request, Response},
};

use super::{authenticated_user_id, no_store, parse_json_body, unauthorized_response};

pub(crate) fn saved_client_id(database: &Connection) -> rusqlite::Result<Option<String>> {
    database
        .query_row(
            "SELECT value FROM integration_settings WHERE name = 'github_client_id'",
            [],
            |row| row.get(0),
        )
        .optional()
}

#[derive(Deserialize)]
struct GithubSettings {
    client_id: String,
}

pub(super) fn handle(
    request: &Request,
    database: &Connection,
    app: &App,
) -> rusqlite::Result<Response> {
    if authenticated_user_id(request, database)?.is_none() {
        return Ok(no_store(unauthorized_response()));
    }

    match request.method.as_str() {
        "GET" => {}
        "PUT" => {
            let input: GithubSettings = match parse_json_body(request) {
                Ok(input) => input,
                Err(response) => return Ok(no_store(response)),
            };
            let client_id = input.client_id.trim();
            if client_id.len() > 128
                || !client_id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
            {
                return Ok(no_store(Response::json(
                    "400 Bad Request",
                    json!({
                        "error": "Client ID 格式无效，请使用 GitHub App 设置页上的 Client ID。"
                    }),
                )));
            }

            if client_id.is_empty() {
                database.execute(
                    "DELETE FROM integration_settings WHERE name = 'github_client_id'",
                    [],
                )?;
                app.github_auth().configure(None);
            } else {
                database.execute(
                    "INSERT INTO integration_settings (name, value) VALUES ('github_client_id', ?1)
                     ON CONFLICT(name) DO UPDATE SET value = excluded.value",
                    [client_id],
                )?;
                app.github_auth().configure(Some(client_id));
            }
        }
        _ => {
            return Ok(no_store(Response::json(
                "405 Method Not Allowed",
                json!({"error": "请求方法不支持。"}),
            )));
        }
    }

    Ok(no_store(Response::json(
        "200 OK",
        json!({
            "saved_client_id": saved_client_id(database)?,
            "effective_client_id": app.github_auth().client_id(),
        }),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sessions_can_save_a_client_id_and_saved_ids_reload() {
        let mut database = Connection::open_in_memory().unwrap();
        crate::migrations::migrate(&mut database).unwrap();
        database.execute_batch(
            "INSERT INTO users (id, username, password_hash, created_at) VALUES (1, 'admin', 'hash', 0);
             INSERT INTO sessions (token, user_id, expires_at) VALUES ('test', 1, 9999999999);",
        ).unwrap();
        let app = App::new();
        let mut request = Request {
            method: "PUT".into(),
            path: "/api/admin/integrations/github".into(),
            target: "/api/admin/integrations/github".into(),
            headers: Default::default(),
            body: br#"{"client_id":"Iv1.example"}"#.to_vec(),
        };

        assert_eq!(
            handle(&request, &database, &app).unwrap().status,
            "401 Unauthorized"
        );
        assert!(saved_client_id(&database).unwrap().is_none());
        request
            .headers
            .insert("cookie".into(), "formicary_session=test".into());
        assert_eq!(handle(&request, &database, &app).unwrap().status, "200 OK");
        assert_eq!(app.github_auth().client_id(), Some("Iv1.example"));

        let restarted = App::new();
        restarted
            .github_auth()
            .configure(saved_client_id(&database).unwrap().as_deref());
        assert_eq!(restarted.github_auth().client_id(), Some("Iv1.example"));

        request.body = br#"{"client_id":""}"#.to_vec();
        assert_eq!(handle(&request, &database, &app).unwrap().status, "200 OK");
        assert!(saved_client_id(&database).unwrap().is_none());
        assert_eq!(
            app.github_auth().client_id(),
            App::new().github_auth().client_id()
        );
    }
}
