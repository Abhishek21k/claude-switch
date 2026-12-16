//! Gateway input and saved, non-credential settings.

use crate::atomic;
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayInput {
    Keep,
    Remove,
    Url(String),
    Json {
        url: String,
        settings: BTreeMap<String, String>,
        dropped: Vec<String>,
    },
}

pub fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub fn credential_name(name: &str) -> bool {
    // These provider toggles control authentication without supplying credentials.
    let upper = name.to_ascii_uppercase();
    if upper
        .strip_prefix("CLAUDE_CODE_SKIP_")
        .and_then(|name| name.strip_suffix("_AUTH"))
        .is_some_and(|provider| {
            !provider.is_empty() && provider.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
    {
        return false;
    }
    const JOINED: &[&str] = &[
        "APIKEY",
        "AUTHTOKEN",
        "ACCESSTOKEN",
        "SECRETKEY",
        "PRIVATEKEY",
        "REFRESHTOKEN",
        "SESSIONTOKEN",
        "BEARERTOKEN",
        "AUTHORIZATIONTOKEN",
        "CLIENTSECRET",
        "APITOKEN",
    ];
    let credential_word = |word: &str| {
        matches!(
            word.to_ascii_uppercase().as_str(),
            "TOKEN"
                | "KEY"
                | "SECRET"
                | "PASSWORD"
                | "CREDENTIAL"
                | "CREDENTIALS"
                | "HEADERS"
                | "AUTH"
                | "AUTHORIZATION"
                | "BEARER"
                | "PASSWD"
                | "PASSPHRASE"
                | "COOKIE"
        )
    };
    name.split(['_', '-', '.']).any(|part| {
        let upper = part.to_ascii_uppercase();
        if JOINED.iter().any(|joined| upper.contains(joined)) {
            return true;
        }
        let bytes = part.as_bytes();
        let mut start = 0;
        for index in 1..bytes.len() {
            if bytes[index].is_ascii_uppercase()
                && (bytes[index - 1].is_ascii_lowercase()
                    || bytes[index - 1].is_ascii_digit()
                    || (bytes[index - 1].is_ascii_uppercase()
                        && bytes.get(index + 1).is_some_and(u8::is_ascii_lowercase)))
            {
                if credential_word(&part[start..index]) {
                    return true;
                }
                start = index;
            }
        }
        credential_word(&part[start..])
    })
}

pub(crate) fn credential_value(value: &str) -> Option<&'static str> {
    let value = value.trim();
    if value.starts_with("sk-") {
        return Some("key-like value");
    }
    let (scheme, remainder) = value.split_once("://")?;
    if scheme
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        && scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
        && remainder
            .split(['/', '?', '#'])
            .next()
            .is_some_and(|authority| authority.contains('@'))
    {
        return Some("URL with user information");
    }
    None
}

pub fn normalize_base_url(input: &str) -> Result<String> {
    if input.is_empty()
        || input.len() > 2048
        || !input.bytes().all(|b| (0x21..=0x7e).contains(&b))
        || input.contains(['?', '#'])
    {
        bail!("Invalid gateway base URL.");
    }
    let (scheme, rest) = input
        .split_once("://")
        .ok_or_else(|| anyhow::anyhow!("Invalid gateway base URL."))?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        bail!("Invalid gateway base URL.");
    }
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() || authority.contains('@') {
        bail!("Invalid gateway base URL.");
    }
    let (host, port) = if authority.starts_with('[') {
        let end = authority
            .find(']')
            .ok_or_else(|| anyhow::anyhow!("Invalid gateway base URL."))?;
        let host = &authority[..=end];
        let suffix = &authority[end + 1..];
        if host.len() < 4
            || !host[1..host.len() - 1]
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':')
            || (!suffix.is_empty() && !suffix.starts_with(':'))
        {
            bail!("Invalid gateway base URL.");
        }
        (host, suffix)
    } else {
        let (host, port) = authority
            .split_once(':')
            .map_or((authority, ""), |(h, _)| (h, &authority[h.len()..]));
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        {
            bail!("Invalid gateway base URL.");
        }
        (host, port)
    };
    if !port.is_empty() && (port.len() == 1 || !port[1..].bytes().all(|b| b.is_ascii_digit())) {
        bail!("Invalid gateway base URL.");
    }
    let host = host.to_ascii_lowercase();
    if scheme == "http" && !matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]") {
        bail!("Invalid gateway base URL.");
    }
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        Ok(format!("{scheme}://{host}{port}"))
    } else {
        Ok(format!("{scheme}://{host}{port}/{path}"))
    }
}

pub fn host(url: &str) -> &str {
    let authority = url
        .split_once("://")
        .map_or("", |(_, rest)| rest.split('/').next().unwrap_or(""));
    if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .map_or(authority, |h| &authority[..h.len() + 1])
    } else {
        authority.split(':').next().unwrap_or("")
    }
}

pub fn parse_gateway_input(input: &str) -> Result<GatewayInput> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(GatewayInput::Keep);
    }
    if trimmed.eq_ignore_ascii_case("none") {
        return Ok(GatewayInput::Remove);
    }
    if trimmed.starts_with('{') {
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|_| anyhow::anyhow!("That isn't a base URL or a settings JSON object."))?;
        let object = value
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("That isn't a base URL or a settings JSON object."))?;
        let settings = match object.get("env") {
            Some(env) => env
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("Gateway JSON env must be an object."))?,
            None => object,
        };
        let mut kept = BTreeMap::new();
        let mut dropped = Vec::new();
        for (name, value) in settings {
            let named_credential = credential_name(name);
            let supported_name = valid_env_name(name)
                || (named_credential && valid_env_name(&name.replace(['-', '.'], "_")));
            if !supported_name {
                bail!("Invalid gateway setting name.");
            }
            if named_credential {
                dropped.push(name.clone());
                continue;
            }
            let Some(value) = value.as_str() else {
                bail!("Gateway setting {name} must be a string.");
            };
            if let Some(reason) = credential_value(value) {
                if name == "ANTHROPIC_BASE_URL" {
                    bail!("Gateway JSON needs a credential-free ANTHROPIC_BASE_URL ({reason}).");
                }
                dropped.push(format!("{name} ({reason})"));
            } else {
                kept.insert(name.clone(), value.to_string());
            }
        }
        let Some(url) = kept.get("ANTHROPIC_BASE_URL") else {
            bail!("Gateway JSON needs ANTHROPIC_BASE_URL.");
        };
        let normalized = normalize_base_url(url)?;
        kept.insert("ANTHROPIC_BASE_URL".into(), normalized.clone());
        dropped.sort_unstable();
        Ok(GatewayInput::Json {
            url: normalized,
            settings: kept,
            dropped,
        })
    } else {
        normalize_base_url(trimmed)
            .map(GatewayInput::Url)
            .map_err(|_| anyhow::anyhow!("That isn't a base URL or a settings JSON object."))
    }
}

pub type Defaults = BTreeMap<String, BTreeMap<String, String>>;
const STORE_ERROR: &str = "gateways.json is unsafe or invalid; no defaults were changed.";

pub fn read_defaults(base_dir: &Path) -> Result<Defaults> {
    let path = base_dir.join("gateways.json");
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Defaults::new()),
        Err(_) => bail!("{STORE_ERROR}"),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        bail!("{STORE_ERROR}");
    }
    let bytes = fs::read(path).map_err(|_| anyhow::anyhow!("{STORE_ERROR}"))?;
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("{STORE_ERROR}"))?;
    if value.get("version").and_then(Value::as_u64) != Some(1) {
        bail!("{STORE_ERROR}");
    }
    let gateways = value
        .get("gateways")
        .ok_or_else(|| anyhow::anyhow!("{STORE_ERROR}"))?;
    let mut defaults: Defaults =
        serde_json::from_value(gateways.clone()).map_err(|_| anyhow::anyhow!("{STORE_ERROR}"))?;
    for (url, settings) in &mut defaults {
        if normalize_base_url(url).ok().as_deref() != Some(url)
            || settings.get("ANTHROPIC_BASE_URL") != Some(url)
            || settings.keys().any(|name| !valid_env_name(name))
        {
            bail!("{STORE_ERROR}");
        }
    }
    for settings in defaults.values_mut() {
        settings.retain(|name, value| {
            let reason = if credential_name(name) {
                Some("credential setting name")
            } else {
                credential_value(value)
            };
            if let Some(reason) = reason {
                eprintln!("cswitch: warning: ignored {name} in saved gateway defaults ({reason}).");
            }
            reason.is_none()
        });
    }
    Ok(defaults)
}

pub fn write_defaults(base_dir: &Path, defaults: &Defaults) -> Result<()> {
    // Recheck immediately before replacement; never overwrite an unreadable store.
    let _ = read_defaults(base_dir)?;
    atomic::write_private(
        &base_dir.join("gateways.json"),
        &serde_json::to_vec_pretty(&json!({"version": 1, "gateways": defaults}))?,
    )
}

pub fn forget(base_dir: &Path, input: &str) -> Result<String> {
    let url = normalize_base_url(input)?;
    let mut defaults = read_defaults(base_dir)?;
    if defaults.remove(&url).is_none() {
        bail!("No saved defaults for {url}.");
    }
    write_defaults(base_dir, &defaults)?;
    Ok(url)
}

pub fn list(base_dir: &Path) -> Result<String> {
    let defaults = read_defaults(base_dir)?;
    if defaults.is_empty() {
        return Ok("No saved gateway defaults.\n".into());
    }
    let mut output = String::new();
    for (url, settings) in defaults {
        push_wrapped(&mut output, &format!("{url} ({} settings)", settings.len()));
        push_wrapped(
            &mut output,
            &format!(
                "  {}",
                settings.keys().cloned().collect::<Vec<_>>().join(", ")
            ),
        );
    }
    Ok(output)
}

fn push_wrapped(output: &mut String, line: &str) {
    let mut remaining = line;
    while remaining.len() > 120 {
        let (head, tail) = remaining.split_at(120);
        output.push_str(head);
        output.push('\n');
        remaining = tail;
    }
    output.push_str(remaining);
    output.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn g1_parses_keep_remove_url_and_both_json_shapes() {
        // Known-bad: requiring env or treating a JSON object as a URL.
        assert_eq!(parse_gateway_input(" ").unwrap(), GatewayInput::Keep);
        assert_eq!(parse_gateway_input("none").unwrap(), GatewayInput::Remove);
        assert_eq!(parse_gateway_input("NONE").unwrap(), GatewayInput::Remove);
        assert_eq!(
            parse_gateway_input("HTTPS://Gateway.Example.Com/Anthropic/").unwrap(),
            GatewayInput::Url("https://gateway.example.com/Anthropic".into())
        );
        for input in [
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://gateway.example.com/a/","ANTHROPIC_MODEL":"vendor/claude-model[1m]"}}"#,
            r#"{"ANTHROPIC_BASE_URL":"https://gateway.example.com/a/","ANTHROPIC_MODEL":"vendor/claude-model[1m]"}"#,
        ] {
            let GatewayInput::Json {
                url,
                settings,
                dropped,
            } = parse_gateway_input(input).unwrap()
            else {
                panic!("expected JSON");
            };
            assert_eq!(url, "https://gateway.example.com/a");
            assert_eq!(settings["ANTHROPIC_BASE_URL"], url);
            assert_eq!(settings["ANTHROPIC_MODEL"], "vendor/claude-model[1m]");
            assert!(dropped.is_empty());
        }
        assert!(parse_gateway_input("{}").is_err());
        assert!(parse_gateway_input(r#"{"env":{"ANTHROPIC_BASE_URL":"https://gateway.example.com","API_TIMEOUT_MS":12}}"#).unwrap_err().to_string().contains("API_TIMEOUT_MS"));
        assert!(
            parse_gateway_input(
                r#"{"env":{"ANTHROPIC_BASE_URL":"https://gateway.example.com","BAD-NAME":"x"}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn g2_drops_only_credential_segments() {
        // Known-bad: a substring filter drops MAX_OUTPUT_TOKENS or misses CUSTOM_HEADERS.
        let input = r#"{"env":{"ANTHROPIC_BASE_URL":"https://gateway.example.com","ANTHROPIC_AUTH_TOKEN":"TOKEN-CANARY","ANTHROPIC_API_KEY":"TOKEN-CANARY","ANTHROPIC_CUSTOM_HEADERS":"TOKEN-CANARY","ANTHROPIC_FOUNDRY_API_KEY":"TOKEN-CANARY","AWS_SESSION_TOKEN":"TOKEN-CANARY","CLAUDE_CODE_MAX_OUTPUT_TOKENS":"1","API_TIMEOUT_MS":"600000","CLAUDE_CODE_SKIP_BEDROCK_AUTH":"1"}}"#;
        let GatewayInput::Json {
            settings, dropped, ..
        } = parse_gateway_input(input).unwrap()
        else {
            panic!("expected JSON");
        };
        assert_eq!(
            dropped,
            [
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_CUSTOM_HEADERS",
                "ANTHROPIC_FOUNDRY_API_KEY",
                "AWS_SESSION_TOKEN"
            ]
        );
        for name in [
            "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
            "API_TIMEOUT_MS",
            "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
        ] {
            assert!(settings.contains_key(name));
        }
        assert!(
            !serde_json::to_string(&settings)
                .unwrap()
                .contains("TOKEN-CANARY")
        );
    }

    #[test]
    fn expanded_gateway_filter_recognizes_credential_names() {
        for name in [
            "apiKey",
            "authToken",
            "OPENROUTER_APIKEY",
            "X_AUTH",
            "AUTHORIZATION",
            "BEARER_TOKEN",
            "DB_PASSWD",
            "PASSPHRASE",
            "SESSION_COOKIE",
            "client.secret",
            "provider-authToken",
            "MYACCESSTOKEN",
            "X_PRIVATEKEY_PATH",
        ] {
            assert!(credential_name(name), "{name}");
        }
        for name in [
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_MODEL",
            "API_TIMEOUT_MS",
            "AUTHOR_NAME",
            "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
            "maxOutputTokens",
        ] {
            assert!(!credential_name(name), "{name}");
        }
    }

    #[test]
    fn expanded_gateway_filter_keeps_provider_auth_skip_toggles() {
        for name in [
            "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
            "CLAUDE_CODE_SKIP_VERTEX_AUTH",
            "claude_code_skip_vertex_auth",
        ] {
            assert!(!credential_name(name), "{name}");
        }
        for name in [
            "CLAUDE_CODE_SKIP_AUTH_TOKEN",
            "CLAUDE_CODE_SKIP_VERTEX_AUTH_TOKEN",
            "X_SKIP_VERTEX_AUTH",
            "CLAUDE_CODE_SKIP__AUTH",
            "CLAUDE_CODE_SKIP_VERTEX_EXTRA_AUTH",
        ] {
            assert!(credential_name(name), "{name}");
        }
        let input = r#"{"ANTHROPIC_BASE_URL":"https://gateway.example.com","CLAUDE_CODE_SKIP_VERTEX_AUTH":"1"}"#;
        let GatewayInput::Json {
            settings, dropped, ..
        } = parse_gateway_input(input).unwrap()
        else {
            panic!("expected JSON");
        };
        assert_eq!(settings["CLAUDE_CODE_SKIP_VERTEX_AUTH"], "1");
        assert!(dropped.is_empty());

        let unsafe_value = input.replace("\"1\"", "\"sk-synthetic-canary\"");
        let GatewayInput::Json {
            settings, dropped, ..
        } = parse_gateway_input(&unsafe_value).unwrap()
        else {
            panic!("expected JSON");
        };
        assert!(!settings.contains_key("CLAUDE_CODE_SKIP_VERTEX_AUTH"));
        assert_eq!(dropped, ["CLAUDE_CODE_SKIP_VERTEX_AUTH (key-like value)"]);
    }

    #[test]
    fn expanded_gateway_filter_drops_credential_values_without_printing_them() {
        let input = r#"{"ANTHROPIC_BASE_URL":"https://gateway.example.com","HTTPS_PROXY":"https://synthetic-user:synthetic-pass@proxy.example.com","HTTP_PROXY":"http://synthetic-user@proxy.example.com","VENDOR_SETTING":"sk-synthetic-canary","ANTHROPIC_MODEL":"vendor/model"}"#;
        let GatewayInput::Json {
            settings, dropped, ..
        } = parse_gateway_input(input).unwrap()
        else {
            panic!("expected JSON");
        };
        assert_eq!(
            dropped,
            [
                "HTTPS_PROXY (URL with user information)",
                "HTTP_PROXY (URL with user information)",
                "VENDOR_SETTING (key-like value)"
            ]
        );
        assert_eq!(settings.len(), 2);
        assert_eq!(settings["ANTHROPIC_MODEL"], "vendor/model");
        assert!(!format!("{settings:?}{dropped:?}").contains("synthetic"));
    }

    #[test]
    fn expanded_gateway_filter_migrates_old_defaults_on_write() {
        let tmp = TempDir::new().unwrap();
        let url = "https://gateway.example.com";
        let path = tmp.path().join("gateways.json");
        let original = json!({"version": 1, "gateways": { (url): {
            "ANTHROPIC_BASE_URL":url, "ANTHROPIC_MODEL":"vendor/model",
            "OPENROUTER_APIKEY":"synthetic-canary", "HTTPS_PROXY":"https://synthetic-user@proxy.example.com"
        }}}).to_string();
        fs::write(&path, &original).unwrap();

        let defaults = read_defaults(tmp.path()).unwrap();
        assert_eq!(defaults[url].len(), 2);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        write_defaults(tmp.path(), &defaults).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("synthetic"));
    }

    #[test]
    fn g3_url_rule_refuses_credentials_and_unsafe_transport() {
        // Known-bad: accepting userinfo or a query string leaks credentials through a URL.
        assert_eq!(
            normalize_base_url("HTTPS://Gateway.Example.Com/Path///").unwrap(),
            "https://gateway.example.com/Path"
        );
        assert_eq!(
            normalize_base_url("http://LOCALHOST:4000/a/").unwrap(),
            "http://localhost:4000/a"
        );
        for input in [
            "http://gateway.example.com",
            "https://user@gateway.example.com",
            "https://gateway.example.com/a?token=x",
            "https://gateway.example.com/a#frag",
            "https://gateway.example.com/a b",
            "https://",
        ] {
            assert!(normalize_base_url(input).is_err(), "unsafe URL accepted");
        }
    }

    #[test]
    fn d1_url_input_trims_surrounding_whitespace() {
        // Known-bad: passing the untrimmed paste to normalize_base_url rejects a valid URL.
        assert_eq!(
            parse_gateway_input("  https://Gateway.example.com/x/  ").unwrap(),
            GatewayInput::Url("https://gateway.example.com/x".into())
        );
    }

    #[test]
    fn g12_defaults_are_private_normalized_and_never_overwrite_bad_input() {
        // Known-bad: keying defaults by raw URLs or overwriting an unparsable store.
        let temp = TempDir::new().unwrap();
        let base = temp.path();
        let url = normalize_base_url("HTTPS://Gateway.Example.Com/a/").unwrap();
        let settings = BTreeMap::from([
            ("ANTHROPIC_BASE_URL".into(), url.clone()),
            ("ANTHROPIC_MODEL".into(), "vendor/claude-model".into()),
        ]);
        let mut defaults = Defaults::new();
        defaults.insert(url.clone(), settings);
        write_defaults(base, &defaults).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(base.join("gateways.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert_eq!(read_defaults(base).unwrap(), defaults);
        let listed = list(base).unwrap();
        assert!(listed.contains("ANTHROPIC_MODEL"));
        assert!(!listed.contains("vendor/claude-model"));
        assert!(listed.lines().all(|line| line.len() <= 120));
        assert_eq!(forget(base, "https://GATEWAY.EXAMPLE.COM/a/").unwrap(), url);
        assert!(read_defaults(base).unwrap().is_empty());
        fs::write(base.join("gateways.json"), r#"{"version":2,"gateways":{}}"#).unwrap();
        assert!(read_defaults(base).is_err());
        fs::write(base.join("gateways.json"), "bad").unwrap();
        assert!(read_defaults(base).is_err());
        assert!(forget(base, "https://gateway.example.com/a").is_err());
        assert_eq!(fs::read(base.join("gateways.json")).unwrap(), b"bad");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            fs::remove_file(base.join("gateways.json")).unwrap();
            symlink(base.join("missing"), base.join("gateways.json")).unwrap();
            assert!(read_defaults(base).is_err());
        }
    }
}
