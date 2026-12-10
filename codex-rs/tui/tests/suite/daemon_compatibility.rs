//! Exercises daemon compatibility recovery through real TUI startup.

use super::focus_palette::PtyCodex;
use super::focus_palette::write_test_config_with_bundled_models;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use codex_app_server_protocol::InitializeResponse;
use codex_app_server_protocol::JSONRPCMessage;
use futures::SinkExt;
use futures::StreamExt;
use serde_json::json;
use tokio::net::UnixListener;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_session_runs_independently_when_daemon_features_conflict() -> Result<()> {
    for scenario in ["explicit enable", "explicit disable"] {
        let cwd = codex_utils_cargo_bin::repo_root()?;
        let home = tempfile::tempdir_in("/tmp")?;
        write_test_config_with_bundled_models(home.path(), &cwd)?;
        let socket = codex_app_server_client::app_server_control_socket_path(home.path())?;
        std::fs::create_dir_all(socket.parent().unwrap())?;
        let listener = UnixListener::bind(socket.as_path())?;
        let initialize = InitializeResponse {
            user_agent: "daemon-test/0.0.0".into(),
            codex_home: home.path().try_into()?,
            platform_family: std::env::consts::FAMILY.into(),
            platform_os: std::env::consts::OS.into(),
        };
        let server = tokio::spawn(async move {
            let mut socket = loop {
                let (stream, _) = listener.accept().await?;
                if let Ok(socket) = tokio_tungstenite::accept_async(stream).await {
                    break socket;
                }
            };
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let JSONRPCMessage::Request(request) = serde_json::from_str(&text)? else {
                    continue;
                };
                let response = match request.method.as_str() {
                    "initialize" => {
                        json!({"id": request.id, "result": initialize})
                    }
                    "config/read" => {
                        json!({"id": request.id, "result": {"config": {}, "layers": []}})
                    }
                    "configRequirements/read" => {
                        json!({"id": request.id, "result": {"requirements": null}})
                    }
                    "experimentalFeature/list" => json!({"id": request.id, "result": {"data": [{
                        "name": "api_key_model_discovery", "stage": "stable",
                        "displayName": null, "description": null, "announcement": null,
                        "enabled": scenario == "explicit disable", "defaultEnabled": true,
                    }], "nextCursor": null}}),
                    _ => panic!("unexpected request: {}", request.method),
                };
                socket
                    .send(Message::Text(response.to_string().into()))
                    .await?;
            }
            Ok::<_, anyhow::Error>(listener.into_std()?)
        });
        let args = if scenario == "explicit disable" {
            vec!["-c", "features.api_key_model_discovery=false"]
        } else {
            vec!["-c", "features.api_key_model_discovery=true"]
        };
        let mut terminal = PtyCodex::start(&cwd, home, &args)?;
        terminal.wait_for_startup()?;
        terminal.wait_for_screen("Independent session")?;
        let listener = tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 15), server)
            .await
            .context("daemon feature check did not complete")???;
        let (snapshot, warning_end) = match scenario {
            "explicit enable" => (
                "daemon_feature_mismatch",
                "api_key_model_discovery to be enabled.",
            ),
            "explicit disable" => (
                "daemon_override_mismatch",
                "api_key_model_discovery to be disabled.",
            ),
            _ => unreachable!(),
        };
        terminal.wait_for_screen(warning_end)?;
        let screen = terminal.screen_contents();
        let warning = screen
            .lines()
            .find(|line| line.contains("Independent session"))
            .context("missing warning line")?;
        insta::assert_snapshot!(snapshot, warning);
        // Submit the command as one paste event, not a partially buffered key burst.
        terminal.write_input(b"\x1b[200~/status\x1b[201~")?;
        terminal.wait_for_screen("/status")?;
        terminal.write_input(b"\r")?;
        terminal.wait_for_screen("Model:")?;
        ensure!(!terminal.screen_contains("unix://"));
        // No one has accepted since the probe. Even a retry that immediately disconnected
        // and fell back to embedded would still be queued on this nonblocking listener.
        match listener.accept() {
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(err.into()),
            Ok(_) => {
                anyhow::bail!(
                    "TUI reconnected to the daemon after starting independently ({scenario})"
                )
            }
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_preset_is_scoped_to_the_initial_thread() -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let cwd = workspace.path().canonicalize()?;
    for (args, shared) in [
        (&["--approve-for-me"][..], true),
        (
            &[
                "-s",
                "read-only",
                "-a",
                "never",
                "fork",
                "--last",
                "--all",
                "--not-so-yolo",
            ][..],
            true,
        ),
        (
            &["--approve-for-me", "-c", "approval_policy='never'"][..],
            false,
        ),
    ] {
        let home = tempfile::tempdir_in("/tmp")?;
        super::focus_palette::write_test_config(home.path(), &cwd)?;
        let path = home.path().join("config.toml");
        let config = std::fs::read_to_string(&path)?;
        std::fs::write(
            path,
            format!(
                "sandbox_mode = 'read-only'\napproval_policy = 'never'\ntui.status_line = ['permissions', 'approval-mode']\n{config}\n[projects.'/']\ntrust_level = 'trusted'\n"
            ),
        )?;
        app_test_support::create_fake_rollout(
            home.path(),
            "2025-01-02T10-00-00",
            "2025-01-02T10:00:00Z",
            "Fork source",
            Some("openai"),
            /*git_info*/ None,
        )?;
        let (mut daemon, _) = super::unix_daemon::start(home.path(), &[]).await?;
        let mut terminal = PtyCodex::start_cli(&cwd, home, args)?;
        terminal.wait_for_screen("Approve for me")?;
        terminal.write_input(b"\x1b[200~/status\x1b[201~\r")?;
        terminal.wait_for_screen("Session status")?;
        let status = terminal.screen_contents();
        ensure!(
            status.contains("Local background server") == shared,
            "{args:?}: {status}"
        );
        terminal.write_input(b"\x1b[C")?;
        terminal.wait_for_screen("Permissions:")?;
        let status = terminal.screen_contents();
        // Managed network access and additional writable roots can change the label.
        ensure!(
            status
                .lines()
                .any(|line| line.contains("Permissions:")
                    && line.to_lowercase().contains("workspace")),
            "{args:?}: {status}"
        );
        terminal.write_input(b"\x1b")?;
        terminal.wait_for_screen("· Approve for me")?;
        terminal.write_input(b"\x1b[200~/new\x1b[201~\r")?;
        terminal.wait_for_screen("never")?;
        terminal.wait_for_screen("Read Only")?;
        drop(terminal);
        daemon.kill().await?;
    }
    Ok(())
}
