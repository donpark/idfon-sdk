//! `eve-idfon serve` flag shape: a home and exactly one backend (`--eve-url`
//! or `--chat-model`), and a backend never starts without its secret or key.

use std::path::PathBuf;
use std::process::{Command, Output};

fn temp(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("eve-idfon-flags-{}-{name}", std::process::id()))
}

const KEY_ENV: &str = "EVE_IDFON_FLAGS_TEST_KEY";

fn serve(args: &[&str], secret: Option<&str>, chat_key: Option<&str>) -> Output {
    let log = temp("holder.log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_eve-idfon"));
    command
        .args(["serve", "--ephemeral"])
        .args(args)
        .env("IDFON_LOG_FILE", &log)
        .env_remove("IDFON_BRIDGE_SECRET")
        .env_remove("AI_GATEWAY_API_KEY")
        .env_remove(KEY_ENV);
    if let Some(secret) = secret {
        command.env("IDFON_BRIDGE_SECRET", secret);
    }
    if let Some(key) = chat_key {
        command.env(KEY_ENV, key);
    }
    let output = command.output().expect("run eve-idfon");
    let _ = std::fs::remove_file(log);
    output
}

#[test]
fn the_holder_refuses_eve_url_without_a_secret() {
    let home = temp("home");
    let home_arg = home.to_str().unwrap();
    for secret in [None, Some("")] {
        let output = serve(
            &["--home", home_arg, "--eve-url", "http://127.0.0.1:9", "--port", "0"],
            secret,
            None,
        );
        assert!(!output.status.success(), "started with secret {secret:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("IDFON_BRIDGE_SECRET"), "{stderr}");
        assert!(output.stdout.is_empty(), "printed an endpoint");
        assert!(!home.exists(), "touched the home before refusing");
    }
}

#[test]
fn the_holder_refuses_chat_model_without_a_key() {
    let home = temp("home-chat");
    let home_arg = home.to_str().unwrap();
    for (key_env, key) in [(None, None), (Some(KEY_ENV), None), (Some(KEY_ENV), Some(""))] {
        let mut args = vec!["--home", home_arg, "--chat-model", "openai/x"];
        if let Some(name) = key_env {
            args.extend(["--chat-api-key-env", name]);
        }
        let output = serve(&args, Some("s"), key);
        assert!(!output.status.success(), "started with {key_env:?}={key:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let name = key_env.unwrap_or("AI_GATEWAY_API_KEY");
        assert!(stderr.contains(name), "{stderr}");
        assert!(output.stdout.is_empty(), "printed an endpoint");
        assert!(!home.exists(), "touched the home before refusing");
    }
}

#[test]
fn serve_takes_a_home_and_exactly_one_backend() {
    let home = temp("home-shape");
    let home_arg = home.to_str().unwrap();
    let cases: [&[&str]; 11] = [
        // None.
        &["--home", home_arg],
        // Both.
        &[
            "--home",
            home_arg,
            "--eve-url",
            "http://127.0.0.1:9",
            "--port",
            "1",
            "--chat-model",
            "openai/x",
        ],
        &["--home", home_arg, "--chat-model", "openai/x", "--port", "1"],
        // No home.
        &["--eve-url", "http://127.0.0.1:9", "--port", "1"],
        &["--chat-model", "openai/x", "--chat-api-key-env", KEY_ENV],
        // Half a backend.
        &["--home", home_arg, "--eve-url", "http://127.0.0.1:9"],
        &["--home", home_arg, "--chat-instructions-file", "/dev/null"],
        &[
            "--home",
            home_arg,
            "--eve-url",
            "http://127.0.0.1:9",
            "--port",
            "1",
            "--chat-url",
            "http://127.0.0.1:9",
        ],
        &["--home", home_arg, "--chat-forget-after", "86400"],
        // A zero limit.
        &[
            "--home",
            home_arg,
            "--chat-model",
            "openai/x",
            "--chat-api-key-env",
            KEY_ENV,
            "--chat-forget-after",
            "0",
        ],
        // The external socket client is gone.
        &["--home", home_arg, "--ipc-socket", "/tmp/x.sock"],
    ];
    for args in cases {
        let output = serve(args, Some("s"), Some("k"));
        assert!(!output.status.success(), "accepted {args:?}");
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(!home.exists());
}
