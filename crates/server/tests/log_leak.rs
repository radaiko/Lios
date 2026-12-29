//! Credentials must not reach logs through the `log` crate.

use std::sync::{Arc, Mutex};

use axum::extract::ws::{close_code, CloseFrame, Message, Utf8Bytes, WebSocketUpgrade};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use chrono::Utc;
use lios_connectors::infra::{truenas, Api};

const CREDENTIAL: &str = "dummy-api-key-not-a-real-secret";

struct Capture(Arc<Mutex<Vec<String>>>);

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{}: {}", record.level(), record.args()));
    }

    fn flush(&self) {}
}

async fn upgrade(socket: WebSocketUpgrade) -> Response {
    socket.on_upgrade(|mut socket| async move {
        // Let the login arrive, then close with a credential-bearing reason.
        while let Some(Ok(message)) = socket.recv().await {
            if matches!(message, Message::Text(_)) {
                let _ = socket
                    .send(Message::Close(Some(CloseFrame {
                        code: close_code::POLICY,
                        reason: Utf8Bytes::from_static(CREDENTIAL),
                    })))
                    .await;
                return;
            }
        }
    })
}

#[tokio::test]
async fn a_close_reason_with_a_credential_is_not_logged() {
    let records = Arc::new(Mutex::new(Vec::new()));
    log::set_boxed_logger(Box::new(Capture(records.clone()))).unwrap();
    log::set_max_level(log::LevelFilter::Trace);

    let app = Router::new().route("/api/current", get(upgrade));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let api = Api {
        url,
        authorization: CREDENTIAL.to_string(),
        insecure: false,
        ca_pem: None,
    };
    let error = truenas::read(&api, 80.0, Utc::now())
        .await
        .expect_err("the session ends with the close");
    assert!(error.message.contains("login"), "{}", error.message);

    let captured = records.lock().unwrap().clone();
    for record in &captured {
        assert!(!record.contains(CREDENTIAL), "{record}");
    }
    server.abort();
}
