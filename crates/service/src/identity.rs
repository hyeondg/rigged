use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::timeout;

async fn read_name(command: &mut Command) -> Option<String> {
    let output = timeout(
        Duration::from_millis(1500),
        command
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?.trim();
    if text.is_empty() || text.len() > 256 || text.chars().any(char::is_control) {
        return None;
    }
    Some(text.to_owned())
}

pub(super) async fn username(root: &Path) -> String {
    // Leave OAuth credentials with gh. A token inherited from CI or editor
    // tooling can belong to a different account than the signed-in user.
    let mut github = Command::new("gh");
    github
        .args([
            "api",
            "--hostname",
            "github.com",
            "/user",
            "--jq",
            ".login // empty",
        ])
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1");
    if let Some(login) = read_name(&mut github).await
        && login.len() <= 39
        && login
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && !login.starts_with('-')
        && !login.ends_with('-')
    {
        return login;
    }
    let mut git = Command::new("git");
    git.current_dir(root)
        .args(["config", "--get", "user.name"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    read_name(&mut git)
        .await
        .unwrap_or_else(|| format!("uid:{}", rustix::process::geteuid().as_raw()))
}
