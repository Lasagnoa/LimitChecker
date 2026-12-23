use serde::Deserialize;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Deserialize)]
struct ClaudeCredentialsFile {
    #[serde(rename = "claudeAiOauth")]
    claude_ai_oauth: Option<ClaudeOAuthEntry>,
}

#[derive(Deserialize)]
struct ClaudeOAuthEntry {
    #[serde(rename = "accessToken")]
    access_token: String,
    #[serde(rename = "expiresAt")]
    expires_at: u64,
}

#[derive(Deserialize)]
struct CodexCredentialsFile {
    tokens: Option<CodexTokenEntry>,
}

#[derive(Deserialize)]
struct CodexTokenEntry {
    access_token: String,
}

pub enum ClaudeAuth {
    BearerToken(String),
    Unsupported(&'static str),
}

pub fn read_claude_auth() -> Option<ClaudeAuth> {
    if uses_claude_cloud_provider() {
        return Some(ClaudeAuth::Unsupported(
            "cloud provider authentication is selected by Claude Code",
        ));
    }

    if let Some(token) = non_empty_env("ANTHROPIC_AUTH_TOKEN") {
        return Some(ClaudeAuth::BearerToken(strip_bearer_prefix(&token)));
    }

    if non_empty_env("ANTHROPIC_API_KEY").is_some() {
        return Some(ClaudeAuth::Unsupported(
            "ANTHROPIC_API_KEY does not expose Claude Code 5H/7D OAuth usage headers",
        ));
    }

    if let Some(token) = non_empty_env("CLAUDE_CODE_OAUTH_TOKEN") {
        return Some(ClaudeAuth::BearerToken(strip_bearer_prefix(&token)));
    }

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis();
    let local = [
        claude_config_dir(),
        dirs::home_dir().map(|home| home.join(".claude")),
    ];
    let files = local
        .into_iter()
        .flatten()
        .map(|dir| dir.join(".credentials.json"))
        .chain(wsl_credential_paths(".claude", ".credentials.json"))
        .filter_map(|path| std::fs::read(path).ok());
    first_claude_token(files, now_ms).map(ClaudeAuth::BearerToken)
}

fn claude_config_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("CLAUDE_CONFIG_DIR")?);
    crate::storage::external_path(dir).ok()
}

fn uses_claude_cloud_provider() -> bool {
    [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ]
    .iter()
    .any(|name| non_empty_env(name).is_some())
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn strip_bearer_prefix(token: &str) -> String {
    token
        .strip_prefix("Bearer ")
        .or_else(|| token.strip_prefix("bearer "))
        .unwrap_or(token)
        .trim()
        .to_string()
}

fn first_claude_token(
    mut files: impl Iterator<Item = impl AsRef<[u8]>>,
    now_ms: u128,
) -> Option<String> {
    files.find_map(|data| {
        let credentials: ClaudeCredentialsFile = serde_json::from_slice(data.as_ref()).ok()?;
        let oauth = credentials.claude_ai_oauth?;
        let token = oauth.access_token.trim();
        (u128::from(oauth.expires_at) > now_ms && !token.is_empty()).then(|| token.to_owned())
    })
}

pub fn read_codex_token() -> Option<String> {
    dirs::home_dir()
        .into_iter()
        .map(|home| home.join(".codex").join("auth.json"))
        .chain(wsl_credential_paths(".codex", "auth.json"))
        .find_map(|path| {
            let data = std::fs::read(path).ok()?;
            let creds: CodexCredentialsFile = serde_json::from_slice(&data).ok()?;
            let tokens = creds.tokens?;
            let token = tokens.access_token.trim();
            (!token.is_empty()).then(|| token.to_owned())
        })
}

fn wsl_credential_paths(
    config_dir: &'static str,
    file_name: &'static str,
) -> impl Iterator<Item = PathBuf> {
    fn entries(path: impl AsRef<std::path::Path>) -> impl Iterator<Item = std::fs::DirEntry> {
        std::fs::read_dir(path)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
    }

    // ローカルに有効な認証情報があれば WSL にはアクセスしない。
    [r"\\wsl$", r"\\wsl.localhost"]
        .into_iter()
        .flat_map(entries)
        .flat_map(|entry| entries(entry.path().join("home")))
        .map(move |user| user.path().join(config_dir).join(file_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_valid_claude_token_wins_even_if_another_expires_later() {
        let files = [
            r#"{"claudeAiOauth":{"accessToken":"expired","expiresAt":100}}"#,
            r#"{"claudeAiOauth":{"accessToken":" ","expiresAt":200}}"#,
            r#"{"claudeAiOauth":{"accessToken":"chosen","expiresAt":101}}"#,
            r#"{"claudeAiOauth":{"accessToken":"other","expiresAt":999}}"#,
        ];
        let token = first_claude_token(files.into_iter(), 100);
        assert_eq!(token.as_deref(), Some("chosen"));
    }
}
