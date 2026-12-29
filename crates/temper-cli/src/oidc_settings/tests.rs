use super::*;

const BASE: &str = "https://temper.example.org/";
const API: &str = "https://api.temper.example.org";

/// A made-up instance shaped like a cutover: the website answers at the base URL and the API at its
/// own origin, the issuer keeps its trailing slash, the Slack link has its own client id, and the
/// CLI, UI and Slack link carry their own lifetimes.
fn sample() -> OidcSettingsConfig {
    OidcSettingsConfig {
        base_url: BASE.to_owned(),
        api_origin: API.to_owned(),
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
        "INTERNAL_RESOLVE_URL=https://api.temper.example.org/internal/principal/resolve",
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
            "https://api.temper.example.org/internal/saml/reconcile".into()),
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

/// The reason a hand-altered bundle is refused with.
fn refusal_reason(alter: impl FnOnce(&mut SettingsBundle)) -> SettingsRefused {
    let mut bundle = sample().derive();
    alter(&mut bundle);
    check(&bundle).expect_err("the altered bundle must be refused")
}

#[test]
fn the_retired_issuer_rule_names_its_setting_ahead_of_the_api_boot_gate() {
    // A bundle that breaks both the retired-issuer rule and another boot rule is refused for the
    // retired issuer, so the refusal names AUTH_RETIRED_ISSUERS whichever reader the API has.
    let refusal = refusal_reason(|b| {
        *b.api.set_mut("AUTH_RETIRED_ISSUERS").unwrap() = BASE.into();
        *b.api.set_mut("JWKS_URL").unwrap() = "https://elsewhere.example.org/oauth/jwks".into();
    });
    assert_eq!(refusal.setting, "AUTH_RETIRED_ISSUERS");
}

#[test]
fn a_base_url_is_used_only_in_the_form_a_url_parser_reads_it() {
    for base in [
        "https://temper.example.org/.",
        "https://temper.example.org\\",
        "HTTPS://temper.example.org/",
        "https://Temper.example.org/",
        "https://temper.example.org:443/",
    ] {
        let config = OidcSettingsConfig {
            base_url: base.into(),
            ..sample()
        };
        assert_eq!(refused_setting(&config), "AS_ISSUER", "{base}");
    }
}

#[test]
fn a_connector_the_api_would_refuse_is_refused_here() {
    for issuer in [
        "https://user@idp.example.com/",
        "HTTPS://idp.example.com/",
        "https://idp.example.com/?tenant=1",
        "https://[2001:db8::1]/",
        "https://idp.example.com\\",
        "https://idp.example.com:/",
        "https://idp.example.com/\u{7f}",
    ] {
        assert_eq!(
            refused_bundle(|b| b.connector.issuer = issuer.into()),
            "connector issuer",
            "{issuer:?}"
        );
    }
    assert_eq!(
        refused_bundle(|b| b.connector.client_id = "upstream\u{7f}0006".into()),
        "connector client_id"
    );
    assert_eq!(
        refused_bundle(|b| b.connector.verified_email_sub_prefixes = vec!["auth0\u{0}|".into()]),
        "connector verified_email_sub_prefixes"
    );
    // A port and a path stay acceptable, as the API accepts them.
    let mut bundle = sample().derive();
    bundle.connector.issuer = "https://idp.example.com:8443/tenant/".into();
    check(&bundle).expect("a numeric port and a path pass");
}

#[test]
fn first_party_clients_that_share_an_id_are_refused() {
    let config = OidcSettingsConfig {
        mcp_client_id: "web-0002".into(),
        ..sample()
    };
    assert_eq!(refused_setting(&config), "MCP_CLIENT_ID");

    let config = OidcSettingsConfig {
        desktop_client_id: Some("web-0002".into()),
        ..sample()
    };
    assert_eq!(refused_setting(&config), "AS_CLIENTS");

    let mut config = OidcSettingsConfig {
        cli_client_id: "mcp-0003".into(),
        ..sample()
    };
    config
        .lifetimes
        .retain(|(client_id, _, _)| client_id != "cli-0001");
    assert_eq!(refused_setting(&config), "MCP_CLIENT_ID");

    // The CLI and the desktop app register the same callback, so they may share an id.
    let config = OidcSettingsConfig {
        desktop_client_id: Some("cli-0001".into()),
        ..sample()
    };
    render_checked(&config).expect("the CLI and the desktop app may share an id");
}

#[test]
fn each_derived_ui_and_steward_value_must_be_the_one_derived() {
    let ui = |name: &'static str, value: &'static str| {
        refused_bundle(move |b| *b.ui.set_mut(name).unwrap() = value.into())
    };
    assert_eq!(
        ui(
            "OIDC_DISCOVERY_URL",
            "https://temper.example.org/.well-known/openid-configuration"
        ),
        "OIDC_DISCOVERY_URL"
    );
    assert_eq!(
        ui("OIDC_ISSUER", "https://temper.example.org"),
        "OIDC_ISSUER"
    );
    assert_eq!(
        ui("OIDC_AUDIENCE", "https://temper.example.org/"),
        "OIDC_AUDIENCE"
    );
    for name in ["TEMPER_M2M_TOKEN_URL", "TEMPER_AUDITOR_M2M_TOKEN_URL"] {
        assert_eq!(
            refused_bundle(|b| *b.steward.set_mut(name).unwrap() =
                "https://tenant.example-idp.com/oauth/token".into()),
            name
        );
    }
}

#[test]
fn api_values_outside_the_authorization_servers_bounds_are_refused() {
    let api = |name: &'static str, value: &'static str| {
        refused_bundle(move |b| *b.api.set_mut(name).unwrap() = value.into())
    };
    assert_eq!(api("AS_ACCESS_TTL_SECONDS", "0"), "AS_ACCESS_TTL_SECONDS");
    assert_eq!(
        api("AS_REFRESH_TTL_SECONDS", "1.5"),
        "AS_REFRESH_TTL_SECONDS"
    );
    assert_eq!(
        api("AS_REFRESH_CHAIN_MAX_SECONDS", "315360001"),
        "AS_REFRESH_CHAIN_MAX_SECONDS"
    );
    assert_eq!(
        api("AS_REFRESH_REPLAY_GRACE_SECONDS", "-1"),
        "AS_REFRESH_REPLAY_GRACE_SECONDS"
    );
    assert_eq!(
        api(
            "AS_CLIENTS",
            r#"{"cli-0001":["http://temper.example.org/api/auth/cli-callback"]}"#
        ),
        "AS_CLIENTS"
    );
}

#[test]
fn a_resolve_door_refusal_gives_its_real_reason() {
    let refusal = refusal_reason(|b| {
        *b.api.set_mut("INTERNAL_RESOLVE_URL").unwrap() =
            "https://api.temper.example.org/internal/principal/resolve ".into()
    });
    assert_eq!(refusal.setting, "INTERNAL_RESOLVE_URL");
    assert!(refusal.reason.contains("whitespace"), "{}", refusal.reason);

    let refusal = refusal_reason(|b| {
        *b.api.set_mut("INTERNAL_RESOLVE_URL").unwrap() =
            "http://api.temper.example.org/internal/principal/resolve".into()
    });
    assert!(refusal.reason.contains("loopback"), "{}", refusal.reason);
}

#[test]
fn a_base_url_with_a_path_query_or_fragment_is_refused_as_not_an_origin() {
    for base in [
        "https://temper.example.org/tenant",
        "https://temper.example.org/?x",
        "https://temper.example.org/#x",
    ] {
        let config = OidcSettingsConfig {
            base_url: base.into(),
            ..sample()
        };
        let refusal = render_checked(&config).expect_err("refused");
        assert_eq!(refusal.setting, "AS_ISSUER", "{base}");
        assert!(
            refusal.reason.contains("origin"),
            "{base}: {}",
            refusal.reason
        );
    }
}

#[test]
fn a_provider_name_with_a_control_character_is_refused() {
    let config = OidcSettingsConfig {
        provider_name: Some("example\u{7}idp".into()),
        ..sample()
    };
    assert_eq!(refused_setting(&config), "AUTH_PROVIDER_NAME");
}

#[test]
fn a_control_character_in_any_rendered_value_is_refused_by_its_name() {
    // Every setting the sample renders, with the one it leaves out by default.
    let bundle = || {
        OidcSettingsConfig {
            mcp_audience: Some("https://temper.example.org/mcp".into()),
            ..sample()
        }
        .derive()
    };
    check(&bundle()).expect("passes before it is altered");
    type Project = fn(&mut SettingsBundle) -> &mut ProjectSettings;
    let projects: [Project; 3] = [|b| &mut b.api, |b| &mut b.ui, |b| &mut b.steward];
    for project in projects {
        let names: Vec<&str> = project(&mut bundle()).set.iter().map(|s| s.name).collect();
        assert!(!names.is_empty());
        for name in names {
            for control in ['\n', '\u{1b}', '\u{7f}', '\u{85}'] {
                let mut altered = bundle();
                let value = project(&mut altered).set_mut(name).unwrap();
                value.insert(value.len() / 2, control);
                let refusal = check(&altered).expect_err("refused");
                assert_eq!(refusal.setting, name, "{control:?}");
                assert_eq!(refusal.reason, "contains a control character", "{name}");
            }
        }
    }
}

#[test]
fn a_control_character_inside_a_json_setting_is_refused() {
    // Rendered as an escape, so the text of the value holds none.
    let config = OidcSettingsConfig {
        cli_client_id: "cli-0001\n".into(),
        ..sample()
    };
    let refusal = render_checked(&config).expect_err("refused");
    assert_eq!(refusal.setting, "AS_CLIENTS");
    assert_eq!(refusal.reason, "contains a control character");

    let mut config = sample();
    config
        .mcp_redirects
        .push("https://connector.example.net/call\nback".into());
    assert_eq!(refused_setting(&config), "AS_CLIENTS");

    let mut config = sample();
    config.extra_post_logout.push((
        "web-0002".into(),
        vec!["https://temper.example.org\n".into()],
    ));
    let refusal = render_checked(&config).expect_err("refused");
    assert_eq!(refusal.setting, "AS_POST_LOGOUT_REDIRECTS");
    assert_eq!(refusal.reason, "contains a control character");
}

#[test]
fn a_reused_first_party_id_is_named_without_its_control_characters() {
    let mut config = OidcSettingsConfig {
        cli_client_id: "cli\u{1b}[2J".into(),
        ..sample()
    };
    config.extra_clients.push((
        config.cli_client_id.clone(),
        vec!["https://elsewhere.example.org/cb".into()],
    ));
    let shown = render_checked(&config).expect_err("refused").to_string();
    assert!(!shown.contains(char::is_control), "{shown:?}");
}

#[test]
fn a_resolve_door_with_a_space_in_its_path_is_refused() {
    let config = OidcSettingsConfig {
        api_origin: "https://api.temper.example.org/a b".into(),
        ..sample()
    };
    assert_eq!(refused_setting(&config), "INTERNAL_RESOLVE_URL");
}

#[test]
fn a_resolve_door_with_a_password_is_refused() {
    assert_eq!(
        refused_bundle(|b| *b.api.set_mut("INTERNAL_RESOLVE_URL").unwrap() =
            "https://:pw@api.temper.example.org/internal/principal/resolve".into()),
        "INTERNAL_RESOLVE_URL"
    );
}

#[test]
fn a_further_client_may_not_reuse_a_first_party_id() {
    let mut config = sample();
    config.extra_clients.push((
        "web-0002".into(),
        vec!["https://elsewhere.example.org/cb".into()],
    ));
    assert_eq!(refused_setting(&config), "AS_CLIENTS");

    let mut config = sample();
    config.extra_clients.push((
        "preview-0007".into(),
        vec!["https://preview.example.org/auth/callback".into()],
    ));
    render_checked(&config).expect("a further client with its own id passes");
}

#[test]
fn a_resolve_door_on_the_websites_host_is_refused() {
    // The website forwards no /internal path, so each of these would be answered 404.
    for api_origin in [
        "https://temper.example.org",
        "https://temper.example.org/",
        "https://temper.example.org:443",
        "https://TEMPER.example.org",
    ] {
        let config = OidcSettingsConfig {
            api_origin: api_origin.into(),
            ..sample()
        };
        let refusal = render_checked(&config).expect_err("refused");
        assert_eq!(refusal.setting, "INTERNAL_RESOLVE_URL", "{api_origin}");
        assert!(
            refusal.reason.contains("--api-origin"),
            "{}",
            refusal.reason
        );
    }

    // With the website elsewhere, the API may answer at the base URL.
    let config = OidcSettingsConfig {
        api_origin: "https://temper.example.org/".into(),
        app_url: Some("https://app.temper.example.org".into()),
        ..sample()
    };
    let text = render_checked(&config).expect("passes");
    assert!(text.contains(
        "\nINTERNAL_RESOLVE_URL=https://temper.example.org/internal/principal/resolve\n"
    ));
    // The website may answer there under a second name, which this run cannot see, so it says so.
    assert!(
        text.contains("# Confirm before setting:\n#   INTERNAL_RESOLVE_URL — "),
        "{text}"
    );
    let text = render_checked(&sample()).expect("passes");
    assert!(!text.contains("Confirm before setting"), "{text}");
}

#[test]
fn an_api_origin_that_makes_no_usable_address_is_refused() {
    for api_origin in [
        "",
        "api.temper.example.org",
        "http://api.temper.example.org",
        "https://api.temper.example.org\n",
        "https://api.temper.example.org/?x",
        "https://api.temper.example.org/#x",
    ] {
        let config = OidcSettingsConfig {
            api_origin: api_origin.into(),
            ..sample()
        };
        assert_eq!(
            refused_setting(&config),
            "INTERNAL_RESOLVE_URL",
            "{api_origin:?}"
        );
    }
}

/// The path roots the website forwards to the API, read from its proxy's own source.
fn proxied_roots() -> Vec<String> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/temper-ui/src/lib/server/proxy.ts");
    let source = std::fs::read_to_string(path).expect("the website's proxy source");
    let list = source
        .split_once("const PROXIED_ROOTS = [")
        .and_then(|(_, rest)| rest.split_once(']'))
        .expect("PROXIED_ROOTS is an array literal")
        .0;
    let roots: Vec<String> = list
        .split(',')
        .map(|r| r.trim().trim_matches('\'').to_owned())
        .filter(|r| !r.is_empty())
        .collect();
    assert!(roots.iter().all(|r| r.starts_with('/')), "{roots:?}");
    assert!(!roots.is_empty());
    roots
}

#[test]
fn every_address_rendered_on_the_public_host_is_one_the_website_answers() {
    let roots = proxied_roots();
    let bundle = sample().derive();
    let mut paths = 0;
    let settings = [&bundle.api, &bundle.ui, &bundle.steward]
        .into_iter()
        .flat_map(|project| &project.set);
    for setting in settings {
        for (at, _) in setting.value.match_indices(BASE) {
            let path = setting.value[at + BASE.len() - 1..]
                .split('"')
                .next()
                .expect("split yields one piece");
            // The origin itself, and the website's own callback page.
            if path == "/" || path == "/auth/callback" {
                continue;
            }
            paths += 1;
            assert!(
                roots
                    .iter()
                    .any(|r| path.starts_with(&format!("{r}/")) || path == r),
                "{} names {path}, which the website does not forward",
                setting.name
            );
        }
    }
    assert!(paths >= 8, "the bundle renders public addresses: {paths}");
}

#[test]
fn the_connector_command_comes_before_every_setting_and_says_why() {
    let text = render_checked(&sample()).expect("passes");
    let command = text.find("temper admin oidc set").expect("rendered");
    let first_setting = text.find("AS_ISSUER=").expect("rendered");
    assert!(command < first_setting, "{text}");
    let section = &text[..command];
    assert!(section.contains("before the API is promoted"), "{section}");
    assert!(section.contains("switches sign-in at once"), "{section}");
    assert!(!text.contains("once the API is deployed"));
}

/// The names listed under the API project's "On rollback" heading.
fn rollback_names(config: &OidcSettingsConfig) -> Vec<&'static str> {
    let bundle = config.derive();
    let names: Vec<&'static str> = bundle.api.on_rollback.iter().map(|n| n.name).collect();
    let text = render(&bundle);
    let listed = text.split_once("# On rollback:\n").expect("rendered").1;
    for name in &names {
        assert!(listed.contains(&format!("#   {name} — ")), "{listed}");
    }
    names
}

#[test]
fn the_rollback_list_names_each_setting_to_change_and_the_sign_in() {
    assert_eq!(
        rollback_names(&sample()),
        [
            "AUTH_RETIRED_ISSUERS",
            "MCP_CLIENT_ID",
            "SLACK_LINK_CLIENT_ID",
            "temper auth login"
        ]
    );
    let config = OidcSettingsConfig {
        retired_issuers: vec![],
        slack_link_client_id: None,
        lifetimes: vec![],
        ..sample()
    };
    assert_eq!(
        rollback_names(&config),
        ["MCP_CLIENT_ID", "temper auth login"]
    );

    let bundle = sample().derive();
    assert_eq!(bundle.ui.on_rollback[0].name, "OIDC_*");
    assert_eq!(
        bundle.steward.on_rollback[0].name,
        "TEMPER_M2M_*, TEMPER_AUDITOR_M2M_*"
    );
}

#[test]
fn no_setting_is_named_that_nothing_reads() {
    assert!(!SECRET_NAMES.contains(&"AS_SIGNING_KEY_PKCS8_NEXT"));
    let text = render_checked(&sample()).expect("passes");
    assert!(!text.contains("PKCS8_NEXT"));
}
