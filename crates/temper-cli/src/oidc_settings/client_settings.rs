//! The renderer's twins of the authorization server's two per-client settings parsers:
//! `AS_CLIENT_LIFETIMES` (`parseClientLifetimes`, `packages/temper-cloud/src/oauth/lifetimes.ts`)
//! and `AS_POST_LOGOUT_REDIRECTS` (`parsePostLogoutRedirects`, `.../oauth/post-logout.ts`).
//!
//! Both sides read one list of accept and refuse cases, `tests/contracts/as-client-settings.json`,
//! so a value the renderer passes is one the server accepts. On the values the renderer writes the
//! two read JSON alike: a number is read as JavaScript reads it (`86400.0` and `8.64e4` are whole
//! seconds), and a repeated key keeps its last value. serde refuses some text `JSON.parse` reads
//! (a number past `f64`, a lone surrogate escape, nesting past 128 levels), and the twin reports
//! refusals in key order rather than insertion order; the renderer writes none of that text.
//! Messages name the variable and the client at fault, and never echo a configured value.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

/// Ceiling on any configured lifetime: ten years, as `MAX_LIFETIME_SECONDS` in `lifetimes.ts`.
pub const MAX_LIFETIME_SECONDS: u64 = 315_360_000;

const LIFETIMES: &str = "AS_CLIENT_LIFETIMES";
const LIFETIMES_SHAPE: &str = "AS_CLIENT_LIFETIMES must be JSON {clientId: {field: seconds}}";
const POST_LOGOUT_SHAPE: &str = "AS_POST_LOGOUT_REDIRECTS must be JSON {clientId: string[]}";

/// The fields one `AS_CLIENT_LIFETIMES` entry may carry, in the variable's wire spelling.
pub const LIFETIME_FIELDS: [&str; 3] = [
    "access_ttl_seconds",
    "refresh_ttl_seconds",
    "refresh_chain_max_seconds",
];

/// One client's lifetime overrides. An absent field means the global value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ClientLifetimes {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_ttl_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_ttl_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_chain_max_seconds: Option<u64>,
}

impl ClientLifetimes {
    /// Set one field by its wire name. `false` when the name is not one of [`LIFETIME_FIELDS`].
    pub fn set(&mut self, field: &str, seconds: u64) -> bool {
        let slot = match field {
            "access_ttl_seconds" => &mut self.access_ttl_seconds,
            "refresh_ttl_seconds" => &mut self.refresh_ttl_seconds,
            "refresh_chain_max_seconds" => &mut self.refresh_chain_max_seconds,
            _ => return false,
        };
        *slot = Some(seconds);
        true
    }
}

/// `AS_CLIENT_LIFETIMES`, parsed. Keyed by client id.
pub type ClientLifetimeMap = BTreeMap<String, ClientLifetimes>;

/// `AS_POST_LOGOUT_REDIRECTS`, parsed. Keyed by client id; addresses kept verbatim.
pub type PostLogoutRedirects = BTreeMap<String, Vec<String>>;

/// A refused value. The message names the variable and, where there is one, the client at fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingRefused(pub String);

impl std::fmt::Display for SettingRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SettingRefused {}

fn refused(message: impl Into<String>) -> SettingRefused {
    SettingRefused(message.into())
}

/// A client id quoted as `JSON.stringify` quotes it, so both sides name a client alike.
fn quoted(client_id: &str) -> String {
    Value::String(client_id.to_owned()).to_string()
}

/// Parse the top-level object, or refuse with `shape`. Unset and empty are `None`.
fn parse_object(
    raw: Option<&str>,
    shape: &str,
) -> Result<Option<serde_json::Map<String, Value>>, SettingRefused> {
    let Some(raw) = raw.filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        _ => Err(refused(shape)),
    }
}

fn unregistered(variable: &str, client_id: &str) -> SettingRefused {
    refused(format!(
        "{variable} names client {}, which AS_CLIENTS does not register",
        quoted(client_id)
    ))
}

/// A JSON number read as JavaScript reads it, accepted when it is a whole number of seconds from 1
/// to [`MAX_LIFETIME_SECONDS`].
fn whole_seconds(value: &Value) -> Option<u64> {
    let n = value.as_number()?;
    if let Some(u) = n.as_u64() {
        return (1..=MAX_LIFETIME_SECONDS).contains(&u).then_some(u);
    }
    let f = n.as_f64()?;
    let in_range = f.is_finite() && f.fract() == 0.0 && f >= 1.0;
    // In range, `f` is an exact integer far below 2^53, so the cast is lossless.
    (in_range && f <= MAX_LIFETIME_SECONDS as f64).then_some(f as u64)
}

/// Parse an `AS_CLIENT_LIFETIMES` value against the client ids `AS_CLIENTS` registers, refusing it
/// as a whole as `parseClientLifetimes` does. Unset or empty is an empty map.
pub fn parse_client_lifetimes(
    raw: Option<&str>,
    registered: &[&str],
) -> Result<ClientLifetimeMap, SettingRefused> {
    let Some(map) = parse_object(raw, LIFETIMES_SHAPE)? else {
        return Ok(ClientLifetimeMap::new());
    };
    let mut out = ClientLifetimeMap::new();
    for (client_id, entry) in map {
        if !registered.contains(&client_id.as_str()) {
            return Err(unregistered(LIFETIMES, &client_id));
        }
        let Value::Object(fields) = entry else {
            return Err(refused(format!(
                "{LIFETIMES} entry for client {} must be an object",
                quoted(&client_id)
            )));
        };
        let mut lifetimes = ClientLifetimes::default();
        for (field, value) in fields {
            if !LIFETIME_FIELDS.contains(&field.as_str()) {
                return Err(refused(format!(
                    "{LIFETIMES} entry for client {} has unknown field {}; allowed: {}",
                    quoted(&client_id),
                    quoted(&field),
                    LIFETIME_FIELDS.join(", ")
                )));
            }
            let Some(seconds) = whole_seconds(&value) else {
                return Err(refused(format!(
                    "{LIFETIMES} {field} for client {} must be a whole number of seconds from 1 \
                     to {MAX_LIFETIME_SECONDS}",
                    quoted(&client_id)
                )));
            };
            lifetimes.set(&field, seconds);
        }
        out.insert(client_id, lifetimes);
    }
    Ok(out)
}

/// `https`, or `http` on a loopback host; absolute; no fragment. The URL is parsed as the WHATWG
/// URL standard parses it, which is what the server's `new URL` does.
fn is_acceptable_address(address: &str) -> bool {
    if address.contains('#') {
        return false;
    }
    let Ok(url) = url::Url::parse(address) else {
        return false;
    };
    match url.scheme() {
        "https" => true,
        "http" => matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")),
        _ => false,
    }
}

/// Parse an `AS_POST_LOGOUT_REDIRECTS` value against the client ids `AS_CLIENTS` registers,
/// refusing it as a whole as `parsePostLogoutRedirects` does. Unset or empty is an empty map.
pub fn parse_post_logout_redirects(
    raw: Option<&str>,
    registered: &[&str],
) -> Result<PostLogoutRedirects, SettingRefused> {
    let Some(map) = parse_object(raw, POST_LOGOUT_SHAPE)? else {
        return Ok(PostLogoutRedirects::new());
    };
    let mut out = PostLogoutRedirects::new();
    for (client_id, addresses) in map {
        if !registered.contains(&client_id.as_str()) {
            return Err(unregistered("AS_POST_LOGOUT_REDIRECTS", &client_id));
        }
        let Value::Array(items) = addresses else {
            return Err(refused(POST_LOGOUT_SHAPE));
        };
        let mut list = Vec::with_capacity(items.len());
        for item in items {
            let Value::String(address) = item else {
                return Err(refused(POST_LOGOUT_SHAPE));
            };
            list.push(address);
        }
        if !list.iter().all(|a| is_acceptable_address(a)) {
            return Err(refused(format!(
                "AS_POST_LOGOUT_REDIRECTS for client {} must list absolute https addresses (http \
                 only on a loopback host) with no fragment",
                quoted(&client_id)
            )));
        }
        out.insert(client_id, list);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    /// The cross-language case list. Both this suite and the authorization server's read it.
    const CONTRACT: &str = include_str!("../../../../tests/contracts/as-client-settings.json");

    #[derive(Deserialize)]
    struct Refuse {
        mentions: Vec<String>,
        #[serde(default)]
        never_mentions: Vec<String>,
    }

    #[derive(Deserialize)]
    struct Case {
        name: String,
        raw: Option<String>,
        registered: Option<Vec<String>>,
        accept: Option<Value>,
        refuse: Option<Refuse>,
    }

    #[derive(Deserialize)]
    struct Contract {
        registered: Vec<String>,
        #[serde(rename = "AS_CLIENT_LIFETIMES")]
        lifetimes: Vec<Case>,
        #[serde(rename = "AS_POST_LOGOUT_REDIRECTS")]
        post_logout: Vec<Case>,
    }

    fn contract() -> Contract {
        serde_json::from_str(CONTRACT).expect("the contract is valid JSON")
    }

    /// Run every case through `parse`, collecting each disagreement so one run reports them all.
    fn run(
        cases: &[Case],
        default_registered: &[String],
        parse: impl Fn(Option<&str>, &[&str]) -> Result<Value, SettingRefused>,
    ) {
        assert!(!cases.is_empty(), "the contract lists cases");
        let mut failures = Vec::new();
        for case in cases {
            let registered: Vec<&str> = case
                .registered
                .as_deref()
                .unwrap_or(default_registered)
                .iter()
                .map(String::as_str)
                .collect();
            let got = parse(case.raw.as_deref(), &registered);
            match (&case.accept, &case.refuse, got) {
                (Some(want), None, Ok(value)) if &value == want => {}
                (Some(want), None, got) => {
                    failures.push(format!("{}: want accept {want}, got {got:?}", case.name));
                }
                (None, Some(refuse), Err(SettingRefused(message))) => {
                    for mention in &refuse.mentions {
                        if !message.contains(mention.as_str()) {
                            failures.push(format!("{}: message lacks {mention:?}", case.name));
                        }
                    }
                    for absent in &refuse.never_mentions {
                        if message.contains(absent.as_str()) {
                            failures.push(format!("{}: message echoes {absent:?}", case.name));
                        }
                    }
                }
                (None, Some(_), Ok(value)) => {
                    failures.push(format!("{}: want refuse, got accept {value}", case.name));
                }
                _ => failures.push(format!("{}: states neither accept nor refuse", case.name)),
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn client_lifetimes_agree_with_the_shared_contract() {
        let c = contract();
        run(&c.lifetimes, &c.registered, |raw, registered| {
            parse_client_lifetimes(raw, registered)
                .map(|m| serde_json::to_value(m).expect("lifetimes serialize"))
        });
    }

    #[test]
    fn post_logout_redirects_agree_with_the_shared_contract() {
        let c = contract();
        run(&c.post_logout, &c.registered, |raw, registered| {
            parse_post_logout_redirects(raw, registered)
                .map(|m| serde_json::to_value(m).expect("redirects serialize"))
        });
    }
}
