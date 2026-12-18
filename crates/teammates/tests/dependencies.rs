use anyhow::{Result, ensure};
use std::process::Command;

#[test]
fn workspace_binary_has_no_execution_runtime() -> Result<()> {
    let graph = Command::new(env!("CARGO"))
        .args([
            "tree",
            "--locked",
            "--offline",
            "-p",
            "teammates",
            "--edges",
            "normal",
            "--prefix",
            "none",
        ])
        .output()?;
    ensure!(
        graph.status.success(),
        "{}",
        String::from_utf8_lossy(&graph.stderr)
    );
    for line in std::str::from_utf8(&graph.stdout)?.lines() {
        ensure!(
            !matches!(
                line.split_whitespace().next(),
                Some(
                    "agent"
                        | "assignment"
                        | "teammates-legacy"
                        | "teammates-automation"
                        | "rig-core"
                )
            ),
            "unexpected owner dependency {line}"
        );
    }
    Ok(())
}
