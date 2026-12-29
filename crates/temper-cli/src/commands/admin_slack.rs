use temper_core::types::slack::IdpRevocation;

use crate::error::Result;
use crate::format::OutputFormat;

/// Disconnect any Slack principal. Requires system admin.
///
/// The principal is opaque and has 2–4 segments — it is passed whole and never
/// split.
pub async fn disconnect_remote(
    client: &temper_client::TemperClient,
    principal: &str,
    fmt: OutputFormat,
) -> Result<()> {
    let row = client
        .slack()
        .admin_disconnect(principal)
        .await
        .map_err(crate::actions::runtime::client_err_to_temper)?;

    // Render FIRST (JSON to stdout), then consume the payload for the stderr caveats.
    println!("{}", crate::format::render(&row, fmt)?);
    let disconnected = row.disconnected;

    if disconnected.is_empty() {
        crate::output::warning(
            "No link existed for that principal — the disconnect was a no-op (this is not an error).",
        );
    } else {
        let names = disconnected
            .iter()
            .map(|d| d.slack_principal_id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        crate::output::warning(format!("Disconnected: {names}."));
    }

    // `Failed` ONLY — a principal with no stored grant reports `NotAttempted`, and warning
    // "revoke out-of-band" at an operator whose target never had a grant sends them hunting for
    // something that does not exist. This is the live bug the three-state enum replaced.
    if disconnected
        .iter()
        .any(|d| d.idp_revocation == IdpRevocation::Failed)
    {
        crate::output::warning(
            "The identity provider did not confirm revocation; revoke out-of-band if that matters. \
             The local grant was destroyed regardless.",
        );
    }
    crate::output::warning(
        "The profile, its teams and its resources are untouched — disconnect unbinds an identity, \
         it does not deactivate an account.",
    );
    Ok(())
}

/// Retire vaulted Slack grants. Requires system admin. Prints counts only.
pub async fn retire_vault_remote(
    client: &temper_client::TemperClient,
    body: temper_core::types::slack::SlackVaultRetireRequest,
    fmt: OutputFormat,
) -> Result<()> {
    let out = client
        .slack()
        .admin_retire_vault(&body)
        .await
        .map_err(crate::actions::runtime::client_err_to_temper)?;
    println!("{}", crate::format::render(&out, fmt)?);
    let sealed = match (out.eligible_sealed_from, out.eligible_sealed_to) {
        (Some(from), Some(to)) => format!(", last sealed from {from} to {to}"),
        _ => String::new(),
    };
    if !out.executed {
        crate::output::warning(format!(
            "Dry run: {} grant(s) sealed before the cutoff{sealed}. {} would be sent to {} under \
             client {}, and {} will not open and would be kept. {} grant(s) sealed since the \
             cutoff are left alone. Nothing changed. Run again with --execute to retire them.",
            out.eligible,
            out.eligible - out.unopenable,
            out.revoke_url,
            out.client_id,
            out.unopenable,
            out.skipped_newer
        ));
        return Ok(());
    }
    crate::output::warning(format!(
        "Retired {} of {} eligible grant(s){sealed}; the Slack identity links are kept.",
        out.retired, out.eligible
    ));
    if out.revoke_failed > 0 || out.remaining > 0 {
        crate::output::warning(format!(
            "{} revocation(s) failed and {} grant(s) were not reached before the run's deadline; \
             those grants are kept. Run again to finish.",
            out.revoke_failed, out.remaining
        ));
    }
    if out.changed > 0 {
        crate::output::warning(format!(
            "{} grant(s) were sent for revocation but not deleted: each was resealed or removed \
             while the run worked, or its delete waited too long for a lock. Run again to finish \
             any that remain.",
            out.changed
        ));
    }
    if out.unopenable > 0 {
        crate::output::warning(format!(
            "{} grant(s) will not open under the configured vault key and were kept.",
            out.unopenable
        ));
    }
    Ok(())
}
