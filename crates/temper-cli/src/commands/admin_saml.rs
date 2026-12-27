//! `temper admin saml` command shell — I/O around the pure `crate::saml` core. Emit-by-default.
//!
//! `provision` generates the AS signing key + reconcile secret, then renders the consistent env
//! bundle and `kb_saml_idp` SQL from one `SamlProvisionConfig` (shared values equal by
//! construction). It emits to stdout by default, or to `--env-out`/`--sql-out`; `--apply` runs the
//! SQL against `$DATABASE_URL` via `psql`.

use std::io::Write as _;
use std::process::{Command, Stdio};

use dialoguer::{theme::ColorfulTheme, Input};

use crate::error::{Result, TemperError};
use crate::output;
use crate::saml::{self, SamlProvisionConfig};
use temper_core::types::saml_mapping::{
    CreateSamlGroupMappingRequest, RemoveSamlGroupMappingParams,
};

/// AS access-token TTL baked into the emitted env bundle (15 minutes).
const ACCESS_TTL_SECS: u32 = 900;
/// AS refresh-token TTL baked into the emitted env bundle (30 days) — one token's lifetime.
const REFRESH_TTL_SECS: u32 = 2_592_000;
/// Absolute refresh-CHAIN lifetime baked into the emitted env bundle (90 days), measured from the
/// last full login. This, not the TTL above, is the session bound an operator states.
const REFRESH_CHAIN_MAX_SECS: u32 = 7_776_000;

/// The clap `Provision` fields, by value. A params struct (not a long argument list) per the
/// repo's >5-param convention — the interactive-vs-switched surface is wide.
#[derive(Debug)]
pub struct ProvisionArgs {
    pub no_interactive: bool,
    pub instance_url: Option<String>,
    pub api_origin: Option<String>,
    pub idp_key: Option<String>,
    pub idp_cert_file: Option<String>,
    pub idp_sso_url: Option<String>,
    pub idp_entity_id: Option<String>,
    pub nameid_format: String,
    pub email_attr: String,
    pub stable_id_attr: String,
    pub groups_attr: Option<String>,
    pub kid: Option<String>,
    pub clients: Vec<String>,
    pub env_out: Option<String>,
    pub sql_out: Option<String>,
    pub apply: bool,
}

/// Convert a dialoguer prompt failure into a `TemperError` (a setup problem, not a vault-state
/// problem). Mirrors `commands::init::prompt_err`.
fn prompt_err(e: dialoguer::Error) -> TemperError {
    TemperError::Config(format!("prompt error: {e}"))
}

/// Current month as `YYYY-MM` — the default signing-key-id suffix (`as-<YYYY-MM>`).
fn current_yyyymm() -> String {
    chrono::Local::now().format("%Y-%m").to_string()
}

/// Resolve a required field: use the provided flag when non-empty; else prompt (interactive) or
/// error requiring the flag (`--no-interactive`). Mirrors `init::self_host_from_flags`' error style.
fn resolve_field(
    theme: &ColorfulTheme,
    no_interactive: bool,
    provided: Option<String>,
    flag: &str,
    prompt: &str,
) -> Result<String> {
    if let Some(v) = provided.filter(|s| !s.trim().is_empty()) {
        return Ok(v.trim().to_string());
    }
    if no_interactive {
        return Err(TemperError::Config(format!(
            "--no-interactive requires --{flag}"
        )));
    }
    let v: String = Input::with_theme(theme)
        .with_prompt(prompt)
        .interact_text()
        .map_err(prompt_err)?;
    Ok(v.trim().to_string())
}

/// Parse repeated `client_id=redirect_uri` entries into the grouped shape
/// `Vec<(client_id, Vec<redirect_uri>)>`. Multiple entries with the same id accumulate their URIs.
/// Errors on any entry missing `=`.
pub(crate) fn parse_clients(raw: &[String]) -> Result<Vec<(String, Vec<String>)>> {
    parse_grouped_pairs(raw, "--client", "client_id=redirect_uri")
}

/// Parse repeated `key=value` entries of one flag into `Vec<(key, Vec<value>)>`, grouping values
/// by key in first-seen order. Both sides are trimmed; an entry missing `=` or with an empty side
/// is refused, naming `flag` and the expected `shape`.
pub(crate) fn parse_grouped_pairs(
    raw: &[String],
    flag: &str,
    shape: &str,
) -> Result<Vec<(String, Vec<String>)>> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for entry in raw {
        let (id, uri) = entry.split_once('=').ok_or_else(|| {
            TemperError::Config(format!("{flag} '{entry}' must be {shape} (missing '=')"))
        })?;
        let id = id.trim().to_string();
        let uri = uri.trim().to_string();
        if id.is_empty() || uri.is_empty() {
            return Err(TemperError::Config(format!(
                "{flag} '{entry}' must be {shape} (empty side)"
            )));
        }
        match out.iter_mut().find(|(c, _)| *c == id) {
            Some(existing) => existing.1.push(uri),
            None => out.push((id, vec![uri])),
        }
    }
    Ok(out)
}

/// `temper admin saml provision` — generate keys, render the env bundle + kb_saml_idp SQL, and
/// emit (stdout by default, or files); `--apply` runs the SQL via psql. No authenticated client is
/// needed — emit is inert.
pub fn provision(args: ProvisionArgs) -> Result<()> {
    let theme = ColorfulTheme::default();

    // 1. Resolve every field: prompt when interactive, else require the flag.
    let instance_url = resolve_field(
        &theme,
        args.no_interactive,
        args.instance_url,
        "instance-url",
        "Instance base URL (e.g. https://temper.acme.com)",
    )?;
    let api_origin = match args.api_origin.filter(|s| !s.trim().is_empty()) {
        Some(v) => v.trim().to_string(),
        None => instance_url.clone(),
    };
    let idp_key = resolve_field(
        &theme,
        args.no_interactive,
        args.idp_key,
        "idp-key",
        "IdP key (short identifier, e.g. acme-okta)",
    )?;
    let idp_cert_file = resolve_field(
        &theme,
        args.no_interactive,
        args.idp_cert_file,
        "idp-cert-file",
        "Path to the IdP signing certificate (PEM file)",
    )?;
    let idp_sso_url = resolve_field(
        &theme,
        args.no_interactive,
        args.idp_sso_url,
        "idp-sso-url",
        "IdP SSO URL (SAML SingleSignOnService)",
    )?;
    let idp_entity_id = resolve_field(
        &theme,
        args.no_interactive,
        args.idp_entity_id,
        "idp-entity-id",
        "IdP entity id (issuer)",
    )?;

    // groups_attr is optional (omit for authn-only). Interactive prompt allows empty → None.
    let groups_attr = match args.groups_attr.filter(|s| !s.trim().is_empty()) {
        Some(v) => Some(v.trim().to_string()),
        None if args.no_interactive => None,
        None => {
            let v: String = Input::with_theme(&theme)
                .with_prompt("Group-list assertion attribute (Enter to skip — authn-only)")
                .default(String::new())
                .allow_empty(true)
                .interact_text()
                .map_err(prompt_err)?;
            let v = v.trim().to_string();
            if v.is_empty() {
                None
            } else {
                Some(v)
            }
        }
    };

    // Clients: use the repeated --client flags; if interactive and none given, prompt one line.
    let raw_clients = if args.clients.is_empty() && !args.no_interactive {
        let line: String = Input::with_theme(&theme)
            .with_prompt("AS clients (comma-separated client_id=redirect_uri)")
            .default(String::new())
            .allow_empty(true)
            .interact_text()
            .map_err(prompt_err)?;
        line.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
    } else {
        args.clients
    };
    let clients = parse_clients(&raw_clients)?;

    // 2. Read --idp-cert-file into a String.
    let idp_cert = std::fs::read_to_string(&idp_cert_file).map_err(|e| {
        TemperError::Config(format!("reading IdP cert file '{idp_cert_file}': {e}"))
    })?;

    // 3. Generate the AS signing key (PKCS#8 Ed25519 PEM + key id).
    let key = saml::generate_signing_key(args.kid, &current_yyyymm())?;
    // 4. Generate the shared reconcile secret.
    let secret = saml::generate_reconcile_secret();

    // 5. Build the single source of truth for this provisioning run.
    let cfg = SamlProvisionConfig {
        instance_url,
        api_origin,
        idp_key,
        signing_key_pem: key.pem,
        signing_kid: key.kid,
        reconcile_secret: secret,
        clients,
        access_ttl_secs: ACCESS_TTL_SECS,
        refresh_ttl_secs: REFRESH_TTL_SECS,
        refresh_chain_max_secs: REFRESH_CHAIN_MAX_SECS,
        idp_cert: idp_cert.trim_end().to_string(),
        idp_sso_url,
        idp_entity_id,
        nameid_format: args.nameid_format,
        email_attr: args.email_attr,
        stable_id_attr: args.stable_id_attr,
        groups_attr,
    };

    // 6. Render both artifacts from the one config.
    let env = cfg.render_env();
    let sql = cfg.render_idp_sql();

    // 7. Emit env → stdout or --env-out (chmod 0600 — contains the private key).
    match &args.env_out {
        Some(path) => {
            write_env_file(path, &env)?;
            output::dim_err(format!("Wrote env bundle to {path} (mode 0600)"));
        }
        None => println!("{env}"),
    }
    // Emit SQL → stdout or --sql-out.
    match &args.sql_out {
        Some(path) => {
            std::fs::write(path, &sql)
                .map_err(|e| TemperError::Config(format!("writing SQL to '{path}': {e}")))?;
            output::dim_err(format!("Wrote kb_saml_idp SQL to {path}"));
        }
        None => println!("{sql}"),
    }

    // 8. Apply the SQL, or guide the operator.
    if args.apply {
        apply_sql_via_psql(&sql)?;
        output::success_err("Applied kb_saml_idp SQL via psql.");
    } else {
        output::hint(
            "Paste the env bundle into BOTH Vercel functions (temper-api and the Authorization \
             Server), then apply the kb_saml_idp SQL (re-run with --apply, or pipe it to psql).",
        );
    }
    Ok(())
}

/// Write the env bundle to `path` and, on unix, restrict it to owner read/write (0600) since it
/// carries the AS private key.
fn write_env_file(path: &str, env: &str) -> Result<()> {
    std::fs::write(path, env)
        .map_err(|e| TemperError::Config(format!("writing env bundle to '{path}': {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let perms = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(path, perms)
            .map_err(|e| TemperError::Config(format!("setting 0600 on env file '{path}': {e}")))?;
    }
    Ok(())
}

/// Run emitted SQL against `$DATABASE_URL` via `psql` (fail-fast on errors). Requires `psql` on
/// PATH and `DATABASE_URL` set — the same operator-with-DB-credentials contract as
/// `scripts/bootstrap/system-bootstrap.sh --run-root`.
pub fn apply_sql_via_psql(sql: &str) -> Result<()> {
    let db = std::env::var("DATABASE_URL").map_err(|_| {
        TemperError::Config("--apply needs DATABASE_URL (the direct/unpooled Neon URL)".into())
    })?;
    let mut child = Command::new("psql")
        .arg(&db)
        .arg("--set=ON_ERROR_STOP=1")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| {
            TemperError::Config(format!("failed to launch psql (is it installed?): {e}"))
        })?;
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(sql.as_bytes())
        .map_err(|e| TemperError::Config(format!("writing SQL to psql: {e}")))?;
    let status = child
        .wait()
        .map_err(|e| TemperError::Config(format!("waiting on psql: {e}")))?;
    if !status.success() {
        return Err(TemperError::Config(format!("psql exited with {status}")));
    }
    Ok(())
}

/// The `map-group` arguments, by reference.
#[derive(Debug, Clone, Copy)]
pub struct MapGroupArgs<'a> {
    pub idp_key: &'a str,
    pub group: &'a str,
    pub team: &'a str,
    pub role: &'a str,
    pub confirm_elevated: bool,
}

/// `temper admin saml map-group` — resolve `team` via the authenticated client and create the
/// mapping through the admin door, which records it and holds the `maintainer` ceiling.
pub async fn map_group(
    client: &temper_client::TemperClient,
    args: MapGroupArgs<'_>,
    fmt: crate::format::OutputFormat,
) -> Result<()> {
    let role = crate::commands::team::parse_role(args.role)?;
    let team_id = crate::actions::cogmap::resolve_team_id(client, args.team).await?;
    let outcome = client
        .admin()
        .create_saml_group_mapping(&CreateSamlGroupMappingRequest {
            idp_key: args.idp_key.to_string(),
            group: args.group.to_string(),
            team_id,
            role,
            confirm_elevated: args.confirm_elevated,
        })
        .await
        .map_err(crate::actions::runtime::client_err_to_temper)?;
    println!("{}", crate::format::render(&outcome, fmt)?);
    Ok(())
}

/// `temper admin saml unmap-group` — remove a mapping through the admin door. The answer counts
/// the team's IdP memberships, which the removal leaves in place.
pub async fn unmap_group(
    client: &temper_client::TemperClient,
    idp_key: &str,
    group: &str,
    team: &str,
    fmt: crate::format::OutputFormat,
) -> Result<()> {
    let team_id = crate::actions::cogmap::resolve_team_id(client, team).await?;
    let outcome = client
        .admin()
        .remove_saml_group_mapping(&RemoveSamlGroupMappingParams {
            idp_key: idp_key.to_string(),
            group: group.to_string(),
            team_id,
        })
        .await
        .map_err(crate::actions::runtime::client_err_to_temper)?;
    println!("{}", crate::format::render(&outcome, fmt)?);
    Ok(())
}

/// List groups the IdP has actually asserted (kb_saml_seen_groups), most-recent first.
pub fn from_seen(idp_key: &str) -> Result<()> {
    let db = std::env::var("DATABASE_URL")
        .map_err(|_| TemperError::Config("--from-seen needs DATABASE_URL".into()))?;
    let out = std::process::Command::new("psql")
        .arg(&db)
        .arg("-tA")
        .arg("-c")
        .arg(format!(
            "SELECT group_value, last_seen FROM kb_saml_seen_groups \
             WHERE idp_key = '{}' ORDER BY last_seen DESC",
            idp_key.replace('\'', "''")
        ))
        .output()
        .map_err(|e| TemperError::Config(format!("failed to launch psql: {e}")))?;
    if !out.status.success() {
        return Err(TemperError::Config(format!(
            "psql failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    print!("{}", String::from_utf8_lossy(&out.stdout));
    Ok(())
}

/// One probe `temper admin saml verify` ran.
#[derive(Debug, serde::Serialize)]
struct VerifyCheck {
    check: String,
    ok: bool,
    detail: String,
}

/// `temper admin saml verify` — probe a provisioned instance: AS metadata reachable, caller is a
/// system admin (proves the caller holds a governance grant and approved standing), and — with
/// `--db` — exactly one active `kb_saml_idp` row.
///
/// Every probe runs before the verdict. When all pass, stdout carries one document,
/// `{ok: true, checks: [{check, ok, detail}]}`. When any fails, each probe's line goes to stderr
/// and the command fails, so stdout carries only the error payload.
pub async fn verify(
    client: &temper_client::TemperClient,
    instance_url: &str,
    db_check: bool,
    fmt: crate::format::OutputFormat,
) -> Result<()> {
    let base = instance_url.trim_end_matches('/');
    let http = reqwest::Client::new();
    let mut checks: Vec<VerifyCheck> = Vec::new();
    let mut record = |check: &str, ok: bool, detail: String| {
        checks.push(VerifyCheck {
            check: check.to_string(),
            ok,
            detail,
        });
    };

    // 1. AS metadata + JWKS reachable ⇒ AS mode on.
    for path in ["/.well-known/oauth-authorization-server", "/oauth/jwks"] {
        let url = format!("{base}{path}");
        match http.get(&url).send().await {
            Ok(r) if r.status().is_success() => {
                record(path, true, format!("AS reachable: {path}"));
            }
            Ok(r) => record(path, false, format!("{path} → HTTP {}", r.status())),
            Err(e) => record(path, false, format!("{path} unreachable: {e}")),
        }
    }

    // 2. Caller is a system admin (governance grant + approved standing; a silent-403 otherwise).
    match client.admin().get_settings().await {
        Ok(_) => record(
            "system_admin",
            true,
            "caller is a system admin (is_system_admin = true)".to_string(),
        ),
        Err(e) => record(
            "system_admin",
            false,
            format!(
                "admin check failed ({e}) — the caller needs an approved principal standing AND \
a system-admin grant. Promote with `temper admin promote <profile>`; team ownership does not \
confer either."
            ),
        ),
    }

    // 3. Optional: exactly one active kb_saml_idp row.
    if db_check {
        let db = std::env::var("DATABASE_URL")
            .map_err(|_| TemperError::Config("--db needs DATABASE_URL".into()))?;
        let out = std::process::Command::new("psql")
            .arg(&db)
            .arg("-tA")
            .arg("-c")
            .arg("SELECT count(*) FROM kb_saml_idp WHERE is_active")
            .output()
            .map_err(|e| TemperError::Config(format!("failed to launch psql: {e}")))?;
        if !out.status.success() {
            record(
                "active_idp_row",
                false,
                format!("psql failed: {}", String::from_utf8_lossy(&out.stderr)),
            );
        } else {
            let count = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if count == "1" {
                record(
                    "active_idp_row",
                    true,
                    "exactly one active kb_saml_idp row".to_string(),
                );
            } else {
                record(
                    "active_idp_row",
                    false,
                    format!("expected 1 active kb_saml_idp row, found {count}"),
                );
            }
        }
    }

    if checks.iter().all(|c| c.ok) {
        output::plain(crate::format::render(
            &serde_json::json!({ "ok": true, "checks": checks }),
            fmt,
        )?);
        Ok(())
    } else {
        for c in &checks {
            if c.ok {
                output::success_err(&c.detail);
            } else {
                output::error(&c.detail);
            }
        }
        Err(TemperError::Api("one or more SAML checks failed".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_requires_database_url() {
        // SAFETY: single-threaded test; no other test reads DATABASE_URL concurrently here.
        let saved = std::env::var("DATABASE_URL").ok();
        std::env::remove_var("DATABASE_URL");
        let err = apply_sql_via_psql("SELECT 1;").unwrap_err();
        assert!(format!("{err}").contains("DATABASE_URL"));
        if let Some(v) = saved {
            std::env::set_var("DATABASE_URL", v);
        }
    }

    #[test]
    fn parse_clients_groups_by_id_and_requires_equals() {
        let parsed = parse_clients(&[
            "temper-cli=https://x/a".to_string(),
            "temper-cli=https://x/b".to_string(),
            "temper-ui=https://x/c".to_string(),
        ])
        .unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].0, "temper-cli");
        assert_eq!(parsed[0].1, vec!["https://x/a", "https://x/b"]);
        assert_eq!(parsed[1].0, "temper-ui");

        let err = parse_clients(&["no-equals".to_string()]).unwrap_err();
        assert!(format!("{err}").contains("client_id=redirect_uri"));
    }
}
