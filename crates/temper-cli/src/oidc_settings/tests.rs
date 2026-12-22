use super::*;

const BASE: &str = "https://temper.example.org/";

/// A made-up instance shaped like a cutover: the issuer keeps its trailing slash, the Slack link
/// has its own client id, and the CLI, UI and Slack link carry their own lifetimes.
fn sample() -> OidcSettingsConfig {
    OidcSettingsConfig {
        base_url: BASE.to_owned(),
        app_url: None,
        provider_name: Some("example_idp".to_owned()),
        cli_client_id: "cli-0001".to_owned(),
        ui_client_id: "web-0002".to_owned(),
        mcp_client_id: "mcp-0003".to_owned(),
        mcp_redirects: vec![
            "http://localhost/callback".to_owned(),
            "http://127.0.0.1/mcp/oauth/callback".to_owned(),
            "https://claude.ai/api/mcp/auth_callback".to_owned(),
        ],
        slack_link_client_id: Some("slack-0004".to_owned()),
        desktop_client_id: Some("desktop-0005".to_owned()),
        extra_clients: vec![],
        lifetimes: vec![
            (
                "cli-0001".to_owned(),
                "access_ttl_seconds".to_owned(),
                86_400,
            ),
            (
                "web-0002".to_owned(),
                "refresh_ttl_seconds".to_owned(),
                1_296_000,
            ),
            (
                "web-0002".to_owned(),
                "refresh_chain_max_seconds".to_owned(),
                2_592_000,
            ),
            (
                "slack-0004".to_owned(),
                "refresh_ttl_seconds".to_owned(),
                2_592_000,
            ),
            (
                "slack-0004".to_owned(),
                "refresh_chain_max_seconds".to_owned(),
                31_536_000,
            ),
        ],
        extra_post_logout: vec![],
        globals: GlobalLifetimes::default(),
        mcp_audience: None,
        retired_issuers: vec!["https://tenant.example-idp.com/".to_owned()],
        connector: ConnectorConfig {
            connector_key: "example-idp".to_owned(),
            issuer: "https://tenant.example-idp.com/".to_owned(),
            client_id: "upstream-0006".to_owned(),
            verified_email_sub_prefixes: vec!["google-oauth2|".to_owned()],
        },
    }
}

/// The setting a config's bundle is refused for.
fn refused_setting(config: &OidcSettingsConfig) -> String {
    render_checked(config)
        .expect_err("the bundle must be refused")
        .setting
}

/// The setting a hand-altered bundle is refused for.
fn refused_bundle(alter: impl FnOnce(&mut SettingsBundle)) -> String {
    let mut bundle = sample().derive();
    check(&bundle).expect("the sample bundle passes before it is altered");
    alter(&mut bundle);
    check(&bundle)
        .expect_err("the altered bundle must be refused")
        .setting
}

fn unset(project: &mut ProjectSettings, name: &str) {
    project.set.retain(|s| s.name != name);
}

#[test]
fn the_sample_bundle_passes_and_derives_every_issuer_shaped_value_from_the_base() {
    let text = render_checked(&sample()).expect("the sample passes");
    for line in [
        "AS_ISSUER=https://temper.example.org/",
        "AUTH_ISSUER=https://temper.example.org/",
        "JWKS_URL=https://temper.example.org/oauth/jwks",
        "AS_AUDIENCE=https://temper.example.org/api",
        "AUTH_AUDIENCE=https://temper.example.org/api",
        "AUTH_PROVIDER_NAME=example_idp",
        "MCP_CLIENT_ID=mcp-0003",
        "SLACK_LINK_CLIENT_ID=slack-0004",
        "INTERNAL_RESOLVE_URL=https://temper.example.org/internal/principal/resolve",
        "AUTH_RETIRED_ISSUERS=https://tenant.example-idp.com/",
        "APP_URL=https://temper.example.org",
        "OIDC_ISSUER=https://temper.example.org/",
        "OIDC_CLIENT_ID=web-0002",
        "OIDC_DISCOVERY_URL=https://temper.example.org/.well-known/oauth-authorization-server",
        "OIDC_AUDIENCE=https://temper.example.org/api",
        "OIDC_PUBLIC_CLIENT=true",
        "TEMPER_M2M_TOKEN_URL=https://temper.example.org/oauth/token",
        "TEMPER_AUDITOR_M2M_TOKEN_URL=https://temper.example.org/oauth/token",
        r#"AS_POST_LOGOUT_REDIRECTS={"web-0002":["https://temper.example.org"]}"#,
        "temper admin oidc set example-idp --issuer https://tenant.example-idp.com/ \
         --client-id upstream-0006 --provider-tag example_idp \
         --verified-email-prefix 'google-oauth2|' --active",
    ] {
        assert!(
            text.lines().any(|l| l == line),
            "missing line {line}\n{text}"
        );
    }

    let bundle = sample().derive();
    let clients: BTreeMap<String, Vec<String>> =
        serde_json::from_str(bundle.api.get("AS_CLIENTS").expect("rendered")).expect("JSON");
    assert_eq!(
        clients["slack-0004"],
        ["https://temper.example.org/api/auth/slack/callback"],
        "the Slack link's entry holds only its callback"
    );
    assert_eq!(
        clients["web-0002"],
        ["https://temper.example.org/auth/callback"]
    );
    assert_eq!(
        clients["cli-0001"],
        ["https://temper.example.org/api/auth/cli-callback"]
    );
    assert_eq!(clients["desktop-0005"], clients["cli-0001"]);
}

#[test]
fn secrets_are_listed_by_name_and_never_given_a_value() {
    let text = render_checked(&sample()).expect("the sample passes");
    for name in SECRET_NAMES {
        let assigned = format!("{name}=");
        assert!(
            !text.lines().any(|l| l.starts_with(&assigned)),
            "{name} must never be assigned"
        );
    }
    for name in [
        "AS_SIGNING_KEY_PKCS8",
        "INTERNAL_RECONCILE_SECRET",
        "AS_OIDC_CLIENT_SECRET",
        "TEMPER_M2M_CLIENT_SECRET",
        "TEMPER_AUDITOR_M2M_CLIENT_SECRET",
    ] {
        assert!(
            text.lines()
                .any(|l| l.starts_with("#   ") && l.contains(name)),
            "{name} is listed by name"
        );
    }
    assert!(
        text.contains("AS_DCR_CONNECT_ENABLED"),
        "named as one to leave unset"
    );
    assert!(!text.contains("AS_DCR_CONNECT_ENABLED="));

    assert_eq!(
        refused_bundle(|b| b.api.push("AS_SIGNING_KEY_PKCS8", "x")),
        "AS_SIGNING_KEY_PKCS8"
    );
}

#[test]
fn issuers_that_differ_by_a_byte_or_carry_whitespace_are_refused() {
    // The API would boot against neither: it matches the minted `iss` byte for byte.
    assert_eq!(
        refused_bundle(
            |b| *b.api.set_mut("AUTH_ISSUER").unwrap() = "https://temper.example.org".into()
        ),
        "AUTH_ISSUER"
    );
    assert_eq!(
        refused_bundle(|b| *b.api.set_mut("AUTH_ISSUER").unwrap() = format!("{BASE} ")),
        "AUTH_ISSUER"
    );
    for base in [format!(" {BASE}"), format!("{BASE}\n")] {
        let config = OidcSettingsConfig {
            base_url: base,
            ..sample()
        };
        assert_eq!(refused_setting(&config), "AS_ISSUER");
    }
}

#[test]
fn a_client_id_that_as_clients_does_not_register_is_refused_where_it_is_named() {
    assert_eq!(
        refused_bundle(|b| *b.api.set_mut("MCP_CLIENT_ID").unwrap() = "mcp-typo".into()),
        "MCP_CLIENT_ID"
    );

    let mut config = sample();
    config
        .lifetimes
        .push(("cli-typo".into(), "access_ttl_seconds".into(), 60));
    assert_eq!(refused_setting(&config), "AS_CLIENT_LIFETIMES");

    let mut config = sample();
    config
        .lifetimes
        .push(("cli-0001".into(), "acess_ttl_seconds".into(), 60));
    assert_eq!(refused_setting(&config), "AS_CLIENT_LIFETIMES");

    let mut config = sample();
    config
        .extra_post_logout
        .push(("web-typo".into(), vec!["https://temper.example.org".into()]));
    assert_eq!(refused_setting(&config), "AS_POST_LOGOUT_REDIRECTS");
}

#[test]
fn the_slack_link_needs_its_own_client_id_holding_only_its_callback() {
    let mut config = OidcSettingsConfig {
        slack_link_client_id: Some("web-0002".into()),
        ..sample()
    };
    config
        .lifetimes
        .retain(|(client_id, _, _)| client_id != "slack-0004");
    assert_eq!(refused_setting(&config), "SLACK_LINK_CLIENT_ID");

    let mut config = sample();
    config.extra_clients.push((
        "slack-0004".into(),
        vec!["https://temper.example.org/auth/callback".into()],
    ));
    assert_eq!(refused_setting(&config), "AS_CLIENTS");
}

#[test]
fn the_connector_provider_tag_must_equal_a_set_auth_provider_name() {
    assert_eq!(
        refused_bundle(|b| b.connector.provider_tag = "auth0".into()),
        "connector provider_tag"
    );
    let config = OidcSettingsConfig {
        provider_name: None,
        ..sample()
    };
    assert_eq!(refused_setting(&config), "AUTH_PROVIDER_NAME");
}

#[test]
fn the_ui_post_logout_address_must_be_exactly_its_app_url() {
    for address in [
        "https://temper.example.org/",
        "https://temper.example.org/bye",
    ] {
        let mut config = sample();
        config
            .extra_post_logout
            .push(("web-0002".into(), vec![address.into()]));
        assert_eq!(
            refused_setting(&config),
            "AS_POST_LOGOUT_REDIRECTS",
            "{address}"
        );
    }
    assert_eq!(
        refused_bundle(|b| *b.api.set_mut("AS_POST_LOGOUT_REDIRECTS").unwrap() = "{}".into()),
        "AS_POST_LOGOUT_REDIRECTS"
    );
}

#[test]
fn a_missing_resolve_door_is_refused() {
    assert_eq!(
        refused_bundle(|b| unset(&mut b.api, "INTERNAL_RESOLVE_URL")),
        "INTERNAL_RESOLVE_URL"
    );
    assert_eq!(
        refused_bundle(|b| *b.api.set_mut("INTERNAL_RESOLVE_URL").unwrap() =
            "https://temper.example.org/internal/saml/reconcile".into()),
        "INTERNAL_RESOLVE_URL"
    );
}

#[test]
fn a_retired_issuer_may_not_be_the_current_one() {
    for retired in ["https://temper.example.org", "https://temper.example.org/"] {
        let config = OidcSettingsConfig {
            retired_issuers: vec!["https://tenant.example-idp.com/".into(), retired.into()],
            ..sample()
        };
        assert_eq!(
            refused_setting(&config),
            "AUTH_RETIRED_ISSUERS",
            "{retired}"
        );
    }
    let config = OidcSettingsConfig {
        retired_issuers: vec!["urn:example:issuer".into()],
        ..sample()
    };
    assert_eq!(refused_setting(&config), "AUTH_RETIRED_ISSUERS");

    let config = OidcSettingsConfig {
        retired_issuers: vec![],
        ..sample()
    };
    let text = render_checked(&config).expect("passes with no retired issuer");
    assert!(!text.contains("AUTH_RETIRED_ISSUERS"));
}

#[test]
fn connect_class_registration_stays_closed_and_the_ui_stays_a_public_client() {
    assert_eq!(
        refused_bundle(|b| b.api.push("AS_DCR_CONNECT_ENABLED", "true")),
        "AS_DCR_CONNECT_ENABLED"
    );
    assert_eq!(
        refused_bundle(|b| unset(&mut b.ui, "OIDC_DISCOVERY_URL")),
        "OIDC_DISCOVERY_URL"
    );
    assert_eq!(
        refused_bundle(|b| *b.ui.set_mut("OIDC_PUBLIC_CLIENT").unwrap() = "false".into()),
        "OIDC_PUBLIC_CLIENT"
    );
}

#[test]
fn an_app_url_elsewhere_moves_the_ui_callback_and_its_sign_out_address_together() {
    let config = OidcSettingsConfig {
        app_url: Some("https://app.temper.example.org".into()),
        ..sample()
    };
    let text = render_checked(&config).expect("passes");
    assert!(text.contains(r#""web-0002":["https://app.temper.example.org/auth/callback"]"#));
    assert!(text
        .contains(r#"AS_POST_LOGOUT_REDIRECTS={"web-0002":["https://app.temper.example.org"]}"#));

    let config = OidcSettingsConfig {
        app_url: Some("https://app.temper.example.org/".into()),
        ..sample()
    };
    assert_eq!(refused_setting(&config), "APP_URL");
}
