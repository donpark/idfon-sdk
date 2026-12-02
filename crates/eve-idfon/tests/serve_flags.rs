//! `eve-idfon serve` flag shape: exactly one of `--eve-url` or
//! `--ipc-socket`, and a bridge never starts without its secret.

use std::path::PathBuf;
use std::process::{Command, Output};

fn temp(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("eve-idfon-flags-{}-{name}", std::process::id()))
}

fn serve(args: &[&str], secret: Option<&str>) -> Output {
    let log = temp("holder.log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_eve-idfon"));
    command
        .args(["serve", "--ephemeral"])
        .args(args)
        .env("IDFON_LOG_FILE", &log)
        .env_remove("IDFON_BRIDGE_SECRET");
    if let Some(secret) = secret {
        command.env("IDFON_BRIDGE_SECRET", secret);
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
        );
        assert!(!output.status.success(), "started with secret {secret:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("IDFON_BRIDGE_SECRET"), "{stderr}");
        assert!(output.stdout.is_empty(), "printed an endpoint");
        assert!(!home.exists(), "touched the home before refusing");
    }
}

#[test]
fn serve_takes_exactly_one_client() {
    let home = temp("home-shape");
    let home_arg = home.to_str().unwrap();
    let cases: [&[&str]; 4] = [
        &["--home", home_arg],
        &["--home", home_arg, "--eve-url", "http://127.0.0.1:9", "--port", "1", "--ipc-socket", "/tmp/x.sock"],
        &["--eve-url", "http://127.0.0.1:9", "--port", "1"],
        &["--home", home_arg, "--eve-url", "http://127.0.0.1:9"],
    ];
    for args in cases {
        let output = serve(args, Some("s"));
        assert!(!output.status.success(), "accepted {args:?}");
        assert_eq!(output.status.code(), Some(2), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    }
    assert!(!home.exists());
}
