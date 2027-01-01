use clap::Parser;
use temper_cli::cli::{
    AdminAction, AdminConnectionAction, AdminErasureAction, AdminMachineAction, AdminOidcAction,
    AdminProfilesAction, AdminRequestsAction, AdminReviewsAction, AdminSamlAction,
    AdminSlackAction, AdminSubscriptionAction, AdminTeamAction, AuthAction, Cli, CogmapCmd,
    Commands, ConfigAction, ContextAction, DataArtifactAction, InvocationCmd, MemoryAction,
    ResourceAction, ResourceMetaAction, SchemaAction, SkillAction, SlackAction, StewardCmd,
    TeamAction,
};
use temper_cli::commands;
use temper_cli::format::OutputFormat;

fn main() {
    // Logs go to STDERR, never stdout: stdout is reserved for machine-readable
    // output (JSON/TOON) so `temper … | jq` stays clean. Without this, library
    // logs — notably ONNX Runtime's `ort` INFO chatter on embed paths — would
    // interleave with the command's JSON on stdout and break parsing.
    //
    // That contract now lives in `temper_telemetry::init` as a named variant with tests behind it,
    // rather than only in this comment — the servers share a seam with the CLI, and a seam is
    // exactly where "surely these four and the fifth should match" gets acted on.
    temper_telemetry::init_cli_logging();

    let mut cli = Cli::parse();

    // The CLI embeds one document for one user, so it should use the machine.
    //
    // It asks for the PERFORMANCE-core count, not `0` ("let ORT decide") and not the
    // total core count — both are measurably worse. On a 12-core M4 Pro, `0` used only
    // ~6 threads (10.77s/segment) and all 12 cores were *also* slower than the 8
    // performance cores (9.73s vs 9.62s), because an intra-op batch advances only as
    // fast as its slowest thread and the efficiency cores drag every barrier. See
    // `temper_ingest::cpu` for the full table (task 019f57d2).
    //
    // On a platform where we cannot honestly detect performance cores, `performance_cores()`
    // returns `None` and we keep today's behavior (`0`) rather than invent a number.
    //
    // The server deliberately does NOT opt in — concurrent ingests could oversubscribe the
    // box, and that case is still unmeasured (task 019f5892).
    //
    // Must run before the first embed: the count is read when the ORT session is lazily built.
    #[cfg(feature = "embed")]
    {
        temper_ingest::embed::set_intra_op_threads(
            temper_ingest::cpu::performance_cores().unwrap_or(0),
        );
        // An explicitly typed flag outranks the ambient environment.
        if let Some(n) = cli.embed_threads {
            temper_ingest::embed::force_intra_op_threads(n);
        }
    }

    // Resolve global output settings once, before dispatch. Color is applied
    // before `run` so all output — including the error path below — obeys it.
    //
    // An Err here means the config file exists but could not be read or parsed
    // (an absent file already defaults), so failing is the only honest outcome:
    // substituting defaults would silently replace the user's configured
    // format/color/limits.
    let global_cfg = match temper_cli::config::load_global_config_defaulting_when_absent() {
        Ok(cfg) => cfg,
        Err(e) => {
            temper_cli::output::error(format!("temper: {e}"));
            temper_telemetry::shutdown_telemetry();
            std::process::exit(1);
        }
    };
    temper_cli::color::apply_color_choice(cli.color.as_deref(), global_cfg.cli.color.as_deref());
    let output_format =
        OutputFormat::resolve_with(cli.format.as_deref(), global_cfg.cli.format.as_deref());

    // A `resource create` sends an idempotency key; fix it here, before dispatch, so the key this
    // invocation sends is known below if the create's answer is lost, and the hint can name it for
    // the retry to reuse (issue #581).
    temper_cli::reconcile_hint::pin_create_idempotency_key(&mut cli.command);

    // Classify the command before dispatch consumes `cli`: was this a
    // lost-ack-prone write (`resource create`/`update`, an executed erasure)? If
    // it later fails with a transport error, the write may have committed anyway
    // — see the hint in the error arm below (issue #581).
    let lost_ack_prone = temper_cli::reconcile_hint::lost_ack_prone(&cli.command);

    let outcome = run(cli, output_format);

    // Drain spans before the process goes away — on BOTH arms.
    //
    // The failure arm below ends in `std::process::exit`, which runs no destructors, so a flush placed
    // only after a success would lose exactly the traces worth having: a command that *failed* is the
    // one someone wants to look at. A no-op when nothing is exporting
    // (`temper_telemetry::export::shutdown_telemetry` returns early with no provider installed), so it
    // costs an un-traced run nothing.
    //
    // `shutdown`, not `force_flush`: this process really is ending, unlike the Vercel functions that
    // are frozen rather than exited and therefore flush per-request.
    if let Err(e) = &outcome {
        // In JSON mode, emit a structured ErrorPayload on stdout so an agent
        // that merges streams and parses JSON gets a parseable payload even on
        // failure. In TOON mode, keep the existing stderr prose rendering — a
        // human at a TTY is no worse off than before.
        let hint = temper_cli::reconcile_hint::reconcile_hint(
            lost_ack_prone.map(temper_cli::reconcile_hint::LostAckProne::as_dispatched),
            e,
        );
        if output_format == OutputFormat::Json {
            let payload = temper_cli::error::render_error_payload(e, hint.as_deref());
            println!("{payload}");
        } else {
            match e {
                temper_cli::error::TemperError::SystemAccessRequired(details) => {
                    temper_cli::access_gate::render_system_access_required(
                        details.email.as_deref(),
                        details.refusal.as_ref(),
                        details.request_url.as_deref(),
                        details.cli_command.as_deref(),
                    );
                }
                temper_cli::error::TemperError::PreconditionFailed(failure) => {
                    temper_cli::output::error(format!(
                        "temper: {}",
                        temper_cli::error::render_precondition_failure(failure)
                    ));
                }
                _ => {
                    temper_cli::output::error(format!("temper: {e}"));
                }
            }
            // A network error on a `create`/`update`, or any unrefused error on an
            // executed erasure, may hide a write that landed: reconcile before retrying.
            // Guidance goes to stderr, so it never touches the payload.
            if let Some(hint) = hint {
                temper_cli::output::hint(&*hint);
            }
        }
        temper_telemetry::shutdown_telemetry();
        std::process::exit(1);
    }

    temper_telemetry::shutdown_telemetry();
}

fn run(cli: Cli, output_format: OutputFormat) -> temper_cli::error::Result<()> {
    match cli.command {
        Commands::Init {
            path,
            no_interactive,
            instance_url,
            auth_domain,
            auth_client_id,
            auth_audience,
            idp,
            auth_server_id,
        } => {
            let vault_path = path
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into()));
            let self_host = temper_cli::commands::init::self_host_from_flags(
                instance_url,
                auth_domain,
                auth_client_id,
                auth_audience,
                Some(idp),
                auth_server_id,
            )?;
            temper_cli::commands::init::run(
                &vault_path,
                no_interactive,
                true,
                output_format,
                self_host,
            )
        }
        Commands::Check { quiet } => {
            let config = temper_cli::config::load(cli.vault.as_deref())?;
            temper_cli::commands::check::run(&config, quiet, output_format)
        }
        Commands::Status { verbose } => {
            let config = temper_cli::config::load(cli.vault.as_deref())?;
            temper_cli::commands::status::run(&config, verbose, output_format)
        }
        Commands::Resource { action } => {
            let config = temper_cli::config::load(cli.vault.as_deref())?;
            match action {
                ResourceAction::Create {
                    r#type,
                    title,
                    context,
                    cogmap,
                    mode,
                    effort,
                    open_meta,
                    goal,
                    task,
                    show_template,
                    stdin: _,
                    body,
                    from,
                    sources,
                    sources_as_edges,
                    no_source,
                    preserve_source,
                    idempotency_key,
                    minted_idempotency_key,
                    act,
                } => {
                    if show_template {
                        let doc_type = r#type.parse::<temper_workflow::frontmatter::DocType>()?;
                        let content = temper_cli::vault::get_template(doc_type)?;
                        print!("{content}");
                        return Ok(());
                    }
                    let title = title.ok_or_else(|| {
                        temper_cli::error::TemperError::Project(
                            "--title is required for resource create".into(),
                        )
                    })?;
                    temper_cli::commands::resource::create(
                        &config,
                        temper_cli::commands::resource::CreateResourceArgs {
                            doc_type: &r#type,
                            title: &title,
                            context: context.as_deref(),
                            cogmap: cogmap.as_deref(),
                            mode: mode.as_deref(),
                            effort: effort.as_deref(),
                            open_meta: open_meta.as_deref(),
                            goal: goal.as_deref(),
                            task: task.as_deref(),
                            body_flag: body,
                            from,
                            sources,
                            sources_as_edges,
                            no_source,
                            preserve_source,
                            idempotency_key: idempotency_key.or(minted_idempotency_key),
                            idempotency_key_given: idempotency_key.is_some(),
                            format: output_format,
                            act: act.into_act_input()?,
                        },
                    )
                }
                ResourceAction::List {
                    r#type,
                    tag,
                    context,
                    cogmap,
                    ids,
                    limit,
                    all,
                    offset,
                    page,
                    sort,
                    title_contains,
                    stage,
                    goal,
                    status,
                    with,
                    without,
                    fields,
                } => temper_cli::commands::resource::list(
                    &config,
                    temper_cli::commands::resource::ListParams {
                        doc_type: r#type.as_deref(),
                        tag: &tag,
                        context: context.as_deref(),
                        cogmap: &cogmap,
                        ids: &ids,
                        limit,
                        all,
                        offset,
                        page,
                        sort: sort.as_deref(),
                        title_contains: title_contains.as_deref(),
                        stage: stage.as_deref(),
                        goal: goal.as_deref(),
                        status: status.as_deref(),
                        format: output_format,
                        with: &with,
                        without: &without,
                        fields: &fields,
                    },
                ),
                ResourceAction::DescribeOpenMeta { local } => {
                    temper_cli::commands::resource::describe_open_meta(local, output_format)
                }
                ResourceAction::DocTypes { local } => {
                    temper_cli::commands::resource::doc_types(local, output_format)
                }
                ResourceAction::DescribeType { name, local } => {
                    temper_cli::commands::resource::describe_type(&name, local, output_format)
                }
                ResourceAction::Connections {
                    r#ref,
                    limit,
                    after,
                } => {
                    temper_cli::commands::resource::connections(&r#ref, limit, after, output_format)
                }
                ResourceAction::CitationAudits { r#ref } => {
                    temper_cli::commands::resource::citation_audits(&r#ref, output_format)
                }
                ResourceAction::Show {
                    r#ref,
                    edges,
                    lineage,
                    provenance,
                    with,
                    without,
                    fields,
                } => temper_cli::commands::resource::show(
                    &config,
                    temper_cli::commands::resource::ShowParams {
                        r#ref: &r#ref,
                        format: output_format,
                        edges,
                        lineage,
                        provenance,
                        with: &with,
                        without: &without,
                        fields: &fields,
                    },
                ),
                ResourceAction::Evidence { r#ref } => {
                    temper_cli::commands::resource::evidence(&config, &r#ref, output_format)
                }
                ResourceAction::ReadBlock { r#ref, block_id } => {
                    temper_cli::commands::resource::read_block(
                        &config,
                        &r#ref,
                        block_id.as_deref(),
                        output_format,
                    )
                }
                ResourceAction::Update {
                    r#ref,
                    type_to,
                    context_to,
                    title,
                    tags,
                    aliases,
                    relates_to,
                    references,
                    depends_on,
                    extends,
                    preceded_by,
                    derived_from,
                    open_meta,
                    open_meta_add,
                    stage,
                    mode,
                    effort,
                    seq,
                    branch,
                    pr,
                    goal,
                    clear_goal,
                    status,
                    body,
                    body_append,
                    idempotency_key,
                    sources,
                    content_block,
                    expect,
                    expect_body,
                    act,
                } => {
                    let params = temper_cli::commands::resource::UpdateParams {
                        r#ref: &r#ref,
                        type_to: type_to.as_deref(),
                        context_to: context_to.as_deref(),
                        title: title.as_deref(),
                        tags: &tags,
                        aliases: &aliases,
                        relates_to: &relates_to,
                        references: &references,
                        depends_on: &depends_on,
                        extends: &extends,
                        preceded_by: &preceded_by,
                        derived_from: &derived_from,
                        open_meta: open_meta.as_deref(),
                        open_meta_add: open_meta_add.as_deref(),
                        stage: stage.as_deref(),
                        mode: mode.as_deref(),
                        effort: effort.as_deref(),
                        seq,
                        branch: branch.as_deref(),
                        pr: pr.as_deref(),
                        goal: goal.as_deref(),
                        clear_goal,
                        status: status.as_deref(),
                        body,
                        body_append,
                        idempotency_key,
                        sources: &sources,
                        content_block,
                        format: output_format,
                        expect: temper_cli::commands::resource::update_expect(
                            expect.into_meta_expect()?,
                            expect_body,
                        ),
                        act: act.into_act_input()?,
                    };
                    temper_cli::commands::resource::update(&config, &params)
                }
                ResourceAction::Annotate {
                    r#ref,
                    sources,
                    content_block,
                    act,
                } => temper_cli::commands::resource::annotate(
                    &config,
                    temper_cli::commands::resource::AnnotateParams {
                        r#ref: &r#ref,
                        sources: &sources,
                        content_block,
                        format: output_format,
                        act: act.into_act_input()?,
                    },
                ),
                ResourceAction::Meta { action } => match action {
                    ResourceMetaAction::Get { r#ref } => {
                        temper_cli::commands::resource::meta_get(&r#ref, output_format)
                    }
                    ResourceMetaAction::Set {
                        r#ref,
                        managed,
                        open,
                        expect,
                        act,
                    } => temper_cli::commands::resource::meta_set(
                        temper_cli::commands::resource::MetaSetParams {
                            r#ref: &r#ref,
                            managed: managed.as_deref(),
                            open: &open,
                            expect: expect.into_meta_expect()?,
                            act: act.into_act_input()?,
                            format: output_format,
                        },
                    ),
                },
                ResourceAction::AuditCitation {
                    block,
                    source,
                    value,
                    reason,
                    act,
                } => temper_cli::commands::resource::audit_citation(
                    temper_cli::commands::resource::AuditCitationParams {
                        block,
                        source: &source,
                        value,
                        reason: reason.as_deref(),
                        act: act.into_act_input()?,
                        format: output_format,
                    },
                ),
                ResourceAction::Delete { r#ref, force, act } => {
                    temper_cli::commands::resource::delete(
                        &config,
                        &r#ref,
                        force,
                        act.into_act_input()?,
                        output_format,
                    )
                }
                ResourceAction::Reassign { r#ref, to } => {
                    temper_cli::commands::resource::reassign(&r#ref, &to, output_format)
                }
                ResourceAction::Grant {
                    r#ref,
                    to_profile,
                    to_team,
                    read,
                    write,
                    grant,
                } => temper_cli::commands::resource::grant(
                    &r#ref,
                    to_profile,
                    to_team,
                    temper_cli::actions::cogmap::Capabilities {
                        read,
                        write,
                        grant_cap: grant,
                    },
                    output_format,
                ),
                ResourceAction::Revoke {
                    r#ref,
                    from_profile,
                    from_team,
                } => temper_cli::commands::resource::revoke(
                    &r#ref,
                    from_profile,
                    from_team,
                    output_format,
                ),
                ResourceAction::Facet {
                    r#ref,
                    values,
                    weight,
                    act,
                } => temper_cli::commands::facet::run(r#ref, values, weight, act, output_format),
                ResourceAction::Facets { r#ref } => {
                    temper_cli::commands::facet::list(r#ref, output_format)
                }
            }
        }
        Commands::DataArtifact { action } => {
            let config = temper_cli::config::load(cli.vault.as_deref())?;
            match action {
                DataArtifactAction::List {
                    r#ref,
                    kind,
                    intent,
                    include_folded,
                    counts,
                    limit,
                    order,
                    after_created,
                    after_id,
                } => temper_cli::commands::data_artifact::list(
                    &config,
                    temper_cli::commands::data_artifact::ListParams {
                        r#ref: &r#ref,
                        kind: kind.as_deref(),
                        intent: intent.as_deref(),
                        include_folded,
                        counts,
                        limit,
                        order: order.map(Into::into),
                        after_created,
                        after_id,
                        format: output_format,
                    },
                ),
                DataArtifactAction::Show { r#ref, artifact_id } => {
                    temper_cli::commands::data_artifact::show(
                        &config,
                        temper_cli::commands::data_artifact::ShowParams {
                            r#ref: &r#ref,
                            artifact_id: &artifact_id,
                            format: output_format,
                        },
                    )
                }
                DataArtifactAction::Get { artifact } => {
                    temper_cli::commands::data_artifact::get_by_id(&artifact, output_format)
                }
                DataArtifactAction::Ask {
                    ask,
                    shape,
                    predicates,
                    limit,
                    after,
                } => {
                    // Resolved at the call site, as `query`'s is, so `--ask -` is testable
                    // without a terminal.
                    use std::io::IsTerminal;
                    temper_cli::commands::data_artifact::ask(
                        temper_cli::commands::data_artifact::AskParams {
                            ask: ask.as_deref(),
                            shape: shape.as_deref(),
                            predicates: &predicates,
                            limit,
                            after: after.as_deref(),
                            stdin_is_tty: std::io::stdin().is_terminal(),
                            format: output_format,
                        },
                    )
                }
                DataArtifactAction::Commit {
                    r#ref,
                    kind,
                    kind_owner,
                    intent,
                    precedence,
                    content,
                    supersedes,
                    act,
                } => temper_cli::commands::data_artifact::commit(
                    &config,
                    temper_cli::commands::data_artifact::CommitParams {
                        r#ref: &r#ref,
                        kind: &kind,
                        kind_owner: kind_owner.as_deref(),
                        intent: &intent,
                        precedence,
                        content_flag: content.as_deref(),
                        supersedes: &supersedes,
                        act: act.into_act_input()?,
                        format: output_format,
                    },
                ),
                DataArtifactAction::Schema { action } => match action {
                    SchemaAction::List { context, cogmap } => {
                        temper_cli::actions::runtime::with_client(|client| {
                            Box::pin(async move {
                                temper_cli::commands::data_artifact::schema_list_remote(
                                    client,
                                    context.as_deref(),
                                    cogmap.as_deref(),
                                    output_format,
                                )
                                .await
                            })
                        })
                    }
                    SchemaAction::Show { r#ref } => {
                        temper_cli::actions::runtime::with_client(|client| {
                            Box::pin(async move {
                                temper_cli::commands::data_artifact::schema_show_remote(
                                    client,
                                    &r#ref,
                                    output_format,
                                )
                                .await
                            })
                        })
                    }
                    SchemaAction::Declare {
                        r#ref,
                        cogmap,
                        kind,
                        kind_owner,
                        enforcement,
                        content,
                        act,
                    } => temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            let wire_enforcement = match enforcement {
                                temper_cli::cli::CliEnforcementMode::Advisory => {
                                    temper_core::types::data_artifact_shape::EnforcementMode::Advisory
                                }
                                temper_cli::cli::CliEnforcementMode::Enforcing => {
                                    temper_core::types::data_artifact_shape::EnforcementMode::Enforcing
                                }
                            };
                            temper_cli::commands::data_artifact::schema_declare_remote(
                                client,
                                temper_cli::commands::data_artifact::SchemaDeclareParams {
                                    context: r#ref.as_deref(),
                                    cogmap: cogmap.as_deref(),
                                    kind: &kind,
                                    kind_owner: kind_owner.as_deref(),
                                    enforcement: wire_enforcement,
                                    content_flag: content.as_deref(),
                                    act: act.into_act_input()?,
                                    format: output_format,
                                },
                            )
                            .await
                        })
                    }),
                },
            }
        }
        Commands::Context { action } => match action {
            ContextAction::Subscribe { name } => {
                temper_cli::commands::context_cmd::subscribe(&name, output_format)
            }
            ContextAction::Unsubscribe { name } => {
                temper_cli::commands::context_cmd::unsubscribe(&name, output_format)
            }
            ContextAction::Create { name, owner } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::context_cmd::create_remote(
                            client,
                            &name,
                            owner.as_deref(),
                            output_format,
                        )
                        .await
                    })
                })
            }
            ContextAction::List { retired } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::context_cmd::list(client, retired, output_format)
                            .await
                    })
                })
            }
            ContextAction::Activity => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::context_cmd::activity(client, output_format).await
                })
            }),
            ContextAction::Share { context, team } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::context_cmd::share_remote(
                            client,
                            &context,
                            &team,
                            output_format,
                        )
                        .await
                    })
                })
            }
            ContextAction::Shares { context } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::context_cmd::shares_remote(
                            client,
                            &context,
                            output_format,
                        )
                        .await
                    })
                })
            }
            ContextAction::Unshare { context, team } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::context_cmd::unshare_remote(
                            client,
                            &context,
                            &team,
                            output_format,
                        )
                        .await
                    })
                })
            }
            ContextAction::Transfer { context, team } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::context_cmd::transfer_remote(
                            client,
                            &context,
                            &team,
                            output_format,
                        )
                        .await
                    })
                })
            }
            ContextAction::Delete { context } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::context_cmd::delete_remote(
                            client,
                            &context,
                            output_format,
                        )
                        .await
                    })
                })
            }
            ContextAction::Show { context } => {
                temper_cli::commands::context_cmd::show(&context, output_format)
            }
            ContextAction::Restore { context } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::context_cmd::restore_remote(
                            client,
                            &context,
                            output_format,
                        )
                        .await
                    })
                })
            }
            ContextAction::Rename { context, name } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::context_cmd::rename_remote(
                            client,
                            &context,
                            &name,
                            output_format,
                        )
                        .await
                    })
                })
            }
            ContextAction::Shape { context, lens } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::context_cmd::shape_remote(
                            client,
                            &context,
                            lens.as_deref(),
                            output_format,
                        )
                        .await
                    })
                })
            }
            ContextAction::RegionMetrics { context, lens } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::context_cmd::region_metrics_remote(
                            client,
                            &context,
                            lens.as_deref(),
                            output_format,
                        )
                        .await
                    })
                })
            }
            ContextAction::Analytics { context } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::context_cmd::analytics_remote(
                            client,
                            &context,
                            output_format,
                        )
                        .await
                    })
                })
            }
            ContextAction::Changes {
                context,
                after,
                limit,
                kinds,
            } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::context_cmd::changes_remote(
                        client,
                        &context,
                        after,
                        limit,
                        kinds,
                        output_format,
                    )
                    .await
                })
            }),
            ContextAction::Materialize { context, threshold } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::context_cmd::materialize_remote(
                            client,
                            &context,
                            threshold,
                            output_format,
                        )
                        .await
                    })
                })
            }
            ContextAction::MaterializeDelta { context, threshold } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::context_cmd::materialize_delta_remote(
                            client,
                            &context,
                            threshold,
                            output_format,
                        )
                        .await
                    })
                })
            }
        },
        Commands::Warmup {
            context,
            sessions,
            goals,
        } => {
            let config = temper_cli::config::load(cli.vault.as_deref())?;
            temper_cli::commands::warmup::run(&config, &context, sessions, goals, output_format)
        }
        Commands::Invitations => temper_cli::actions::runtime::with_client(|client| {
            Box::pin(async move {
                temper_cli::commands::invitations::list_mine(client, output_format).await
            })
        }),
        Commands::Team { action } => match action {
            TeamAction::Join { token } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::team::accept_invitation(client, &token, output_format)
                        .await
                })
            }),
            TeamAction::Invite { team, email, role } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::team::invite_remote(
                            client,
                            &team,
                            &email,
                            &role,
                            output_format,
                        )
                        .await
                    })
                })
            }
            TeamAction::Decline { token } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::team::decline_invitation(client, &token, output_format)
                        .await
                })
            }),
            TeamAction::Invitations { team } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::team::list_invitations_remote(
                            client,
                            &team,
                            output_format,
                        )
                        .await
                    })
                })
            }
            TeamAction::Uninvite {
                team,
                invitation_id,
            } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::team::revoke_invitation_remote(
                        client,
                        &team,
                        &invitation_id,
                        output_format,
                    )
                    .await
                })
            }),
            TeamAction::Show { team } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::team::show_remote(client, &team, output_format).await
                })
            }),
            TeamAction::Leave { team } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::team::leave_remote(client, &team, output_format).await
                })
            }),
            TeamAction::Attach { parent, child } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::team::attach_remote(
                            client,
                            &parent,
                            &child,
                            output_format,
                        )
                        .await
                    })
                })
            }
            TeamAction::Reparent { team, from, to } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::team::reparent_remote(
                            client,
                            &team,
                            &from,
                            &to,
                            output_format,
                        )
                        .await
                    })
                })
            }
            TeamAction::Restore { team } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::team::restore_remote(client, &team, output_format).await
                })
            }),
            TeamAction::RenameSlug { team, slug } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::team::rename_slug_remote(
                            client,
                            &team,
                            &slug,
                            output_format,
                        )
                        .await
                    })
                })
            }
            TeamAction::Detach { parent, child } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::team::detach_remote(
                            client,
                            &parent,
                            &child,
                            output_format,
                        )
                        .await
                    })
                })
            }
            TeamAction::RemoveMember { team, profile } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::team::remove_member_remote(
                            client,
                            &team,
                            &profile,
                            output_format,
                        )
                        .await
                    })
                })
            }
            TeamAction::SetRole {
                team,
                profile,
                role,
            } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::team::set_role_remote(
                        client,
                        &team,
                        &profile,
                        &role,
                        output_format,
                    )
                    .await
                })
            }),
            TeamAction::Update {
                team,
                name,
                description,
            } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::team::update_remote(
                        client,
                        &team,
                        name.as_deref(),
                        description.as_deref(),
                        output_format,
                    )
                    .await
                })
            }),
            TeamAction::Delete { team } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::team::delete_remote(client, &team, output_format).await
                })
            }),
            TeamAction::Reassign { team, from, to } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::team::reassign_remote(
                            client,
                            &team,
                            &from,
                            &to,
                            output_format,
                        )
                        .await
                    })
                })
            }
            TeamAction::Create {
                slug,
                name,
                parent,
                auto_join_role,
            } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::team::create_remote(
                        client,
                        &slug,
                        name.as_deref(),
                        &parent,
                        auto_join_role.as_deref(),
                        output_format,
                    )
                    .await
                })
            }),
            TeamAction::AddMember {
                team,
                profile,
                role,
            } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::team::add_member_remote(
                        client,
                        &team,
                        &profile,
                        &role,
                        output_format,
                    )
                    .await
                })
            }),
            TeamAction::List => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::team::list_remote(client, output_format).await
                })
            }),
            TeamAction::PublicWithin { action } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::team::public_within(client, action, output_format)
                            .await
                    })
                })
            }
        },
        Commands::Admin { action } => match action {
            AdminAction::Settings {
                gating_team_slug,
                instance_name,
                terms_version,
                terms_resource_uri,
            } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    let req = temper_core::types::admin::UpdateSettingsRequest {
                        gating_team_slug,
                        instance_name,
                        terms_version,
                        terms_resource_uri,
                    };
                    temper_cli::commands::admin::settings_remote(client, req, output_format).await
                })
            }),
            AdminAction::Promote { profile, team } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin::promote_remote(
                            client,
                            &profile,
                            team.as_deref(),
                            output_format,
                        )
                        .await
                    })
                })
            }
            AdminAction::Demote { profile } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin::demote_remote(client, &profile, output_format)
                            .await
                    })
                })
            }
            AdminAction::Access { action } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::admin::access_remote(client, &action, output_format).await
                })
            }),
            AdminAction::Ledger {
                subject,
                actor,
                limit,
                offset,
            } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::admin::ledger_remote(
                        client,
                        subject.as_deref(),
                        actor.as_deref(),
                        limit,
                        offset,
                        output_format,
                    )
                    .await
                })
            }),
            AdminAction::Requests { action } => match action {
                AdminRequestsAction::List => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin::requests_list_remote(client, output_format)
                            .await
                    })
                }),
                AdminRequestsAction::Review {
                    id,
                    approve,
                    reject,
                    note,
                } => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin::requests_review_remote(
                            client,
                            &id,
                            approve,
                            reject,
                            note.as_deref(),
                            output_format,
                        )
                        .await
                    })
                }),
            },
            AdminAction::Reviews { action } => match action {
                AdminReviewsAction::List => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin::reviews_list_remote(client, output_format)
                            .await
                    })
                }),
                AdminReviewsAction::Close { id, note } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin::reviews_close_remote(
                                client,
                                &id,
                                note.as_deref(),
                                output_format,
                            )
                            .await
                        })
                    })
                }
            },
            AdminAction::Profiles { action } => match action {
                AdminProfilesAction::List {
                    standing,
                    email_contains,
                    team,
                    limit,
                    offset,
                } => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin::profiles_list_remote(
                            client,
                            standing.as_deref(),
                            email_contains.as_deref(),
                            team.as_deref(),
                            limit,
                            offset,
                            output_format,
                        )
                        .await
                    })
                }),
                AdminProfilesAction::Show { profile, email } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin::profiles_show_remote(
                                client,
                                profile.as_deref(),
                                email.as_deref(),
                                output_format,
                            )
                            .await
                        })
                    })
                }
            },
            AdminAction::Oidc { action } => match action {
                AdminOidcAction::RenderEnv { args } => {
                    temper_cli::commands::admin_oidc_settings::render_env(*args)
                }
                AdminOidcAction::List => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin_oidc::list(client, output_format).await
                    })
                }),
                AdminOidcAction::Set {
                    connector_key,
                    issuer,
                    client_id,
                    provider_tag,
                    verified_email_prefixes,
                    active,
                } => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin_oidc::set(
                            client,
                            &connector_key,
                            temper_core::types::oidc_connector::SetOidcConnectorRequest {
                                issuer,
                                client_id,
                                provider_tag,
                                verified_email_sub_prefixes: verified_email_prefixes,
                                active,
                            },
                            output_format,
                        )
                        .await
                    })
                }),
                AdminOidcAction::Remove { connector_key } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_oidc::remove(
                                client,
                                &connector_key,
                                output_format,
                            )
                            .await
                        })
                    })
                }
            },
            AdminAction::Saml { action } => match action {
                AdminSamlAction::Provision {
                    no_interactive,
                    instance_url,
                    api_origin,
                    idp_key,
                    idp_cert_file,
                    idp_sso_url,
                    idp_entity_id,
                    nameid_format,
                    email_attr,
                    stable_id_attr,
                    groups_attr,
                    kid,
                    clients,
                    env_out,
                    sql_out,
                    apply,
                } => temper_cli::commands::admin_saml::provision(
                    temper_cli::commands::admin_saml::ProvisionArgs {
                        no_interactive,
                        instance_url,
                        api_origin,
                        idp_key,
                        idp_cert_file,
                        idp_sso_url,
                        idp_entity_id,
                        nameid_format,
                        email_attr,
                        stable_id_attr,
                        groups_attr,
                        kid,
                        clients,
                        env_out,
                        sql_out,
                        apply,
                    },
                ),
                AdminSamlAction::MapGroup {
                    idp_key,
                    group,
                    team,
                    role,
                    confirm_elevated,
                    from_seen,
                    apply,
                } => {
                    if apply {
                        Err(temper_cli::error::TemperError::Config(
                            "map-group no longer renders SQL, so --apply is retired: without it, \
                             map-group creates the mapping through the admin API and records it. \
                             Drop --apply to proceed."
                                .into(),
                        ))
                    } else if from_seen {
                        temper_cli::commands::admin_saml::from_seen(&idp_key)
                    } else {
                        // clap `required_unless_present = "from_seen"` guarantees both are
                        // Some in this branch; unwrap defensively rather than panic.
                        let (Some(group), Some(team)) = (group, team) else {
                            return Err(temper_cli::error::TemperError::Config(
                                "map-group requires <group> and <team> unless --from-seen is set"
                                    .into(),
                            ));
                        };
                        temper_cli::actions::runtime::with_client(|client| {
                            Box::pin(async move {
                                temper_cli::commands::admin_saml::map_group(
                                    client,
                                    temper_cli::commands::admin_saml::MapGroupArgs {
                                        idp_key: &idp_key,
                                        group: &group,
                                        team: &team,
                                        role: &role,
                                        confirm_elevated,
                                    },
                                    output_format,
                                )
                                .await
                            })
                        })
                    }
                }
                AdminSamlAction::UnmapGroup {
                    idp_key,
                    group,
                    team,
                } => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin_saml::unmap_group(
                            client,
                            &idp_key,
                            &group,
                            &team,
                            output_format,
                        )
                        .await
                    })
                }),
                AdminSamlAction::Verify { instance_url, db } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_saml::verify(
                                client,
                                &instance_url,
                                db,
                                output_format,
                            )
                            .await
                        })
                    })
                }
            },
            AdminAction::Reembed {
                resource,
                context,
                all,
                limit,
                dry_run,
            } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::admin::reembed_remote(
                        client,
                        resource,
                        context,
                        all,
                        limit,
                        dry_run,
                        output_format,
                    )
                    .await
                })
            }),
            AdminAction::Erasure { action } => {
                temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        match action {
                            AdminErasureAction::Retention { action } => {
                                temper_cli::commands::admin_erasure::retention_remote(
                                    client,
                                    action,
                                    output_format,
                                )
                                .await
                            }
                            AdminErasureAction::Resource {
                                resource,
                                also_strike_blobs,
                                execute,
                            } => {
                                temper_cli::commands::admin_erasure::resource_remote(
                                    client,
                                    &resource,
                                    also_strike_blobs,
                                    execute,
                                    output_format,
                                )
                                .await
                            }
                            AdminErasureAction::Principal {
                                subject,
                                request_reference,
                                execute,
                            } => {
                                temper_cli::commands::admin_erasure::principal_remote(
                                    client,
                                    subject,
                                    request_reference,
                                    execute,
                                    output_format,
                                )
                                .await
                            }
                            AdminErasureAction::BlockHistory {
                                resource,
                                blocks,
                                execute,
                            } => {
                                temper_cli::commands::admin_erasure::block_history_remote(
                                    client,
                                    &resource,
                                    blocks,
                                    execute,
                                    output_format,
                                )
                                .await
                            }
                            AdminErasureAction::Field {
                                resource,
                                field,
                                family,
                                clear,
                                execute,
                            } => {
                                temper_cli::commands::admin_erasure::field_remote(
                                    client,
                                    &resource,
                                    temper_cli::commands::admin_erasure::FieldScrubArgs {
                                        field: field.map(Into::into),
                                        family,
                                        clear,
                                        execute,
                                    },
                                    output_format,
                                )
                                .await
                            }
                        }
                    })
                })
            }
            AdminAction::Reblock {
                resource,
                context,
                all,
                dry_run,
                limit,
                after_id,
            } => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::admin::reblock_remote(
                        client,
                        temper_cli::commands::admin::ReblockInvocation {
                            resource: resource.as_deref(),
                            context: context.as_deref(),
                            all,
                            dry_run,
                            limit,
                            after_id,
                        },
                        output_format,
                    )
                    .await
                })
            }),
            AdminAction::Machine { action } => match action {
                AdminMachineAction::Provision {
                    client_id,
                    label,
                    owner_team,
                    teams,
                    cogmaps,
                } => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin_machine::provision_remote(
                            client,
                            &client_id,
                            &label,
                            owner_team.as_deref(),
                            &teams,
                            &cogmaps,
                            output_format,
                        )
                        .await
                    })
                }),
                AdminMachineAction::Rebind {
                    from,
                    client_id,
                    label,
                    no_revoke_old,
                } => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin_machine::rebind_remote(
                            client,
                            &from,
                            &client_id,
                            &label,
                            no_revoke_old,
                            output_format,
                        )
                        .await
                    })
                }),
                AdminMachineAction::Issue {
                    label,
                    owner_team,
                    teams,
                    cogmaps,
                } => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin_machine::issue_remote(
                            client,
                            &label,
                            owner_team.as_deref(),
                            &teams,
                            &cogmaps,
                            output_format,
                        )
                        .await
                    })
                }),
                AdminMachineAction::RotateSecret { id, grace_seconds } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_machine::rotate_secret_remote(
                                client,
                                &id,
                                grace_seconds,
                                output_format,
                            )
                            .await
                        })
                    })
                }
                AdminMachineAction::List { include_revoked } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_machine::list_remote(
                                client,
                                include_revoked,
                                output_format,
                            )
                            .await
                        })
                    })
                }
                AdminMachineAction::Show { id } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_machine::show_remote(
                                client,
                                &id,
                                output_format,
                            )
                            .await
                        })
                    })
                }
                AdminMachineAction::Revoke { id } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_machine::revoke_remote(
                                client,
                                &id,
                                output_format,
                            )
                            .await
                        })
                    })
                }
            },
            AdminAction::Team { action } => match action {
                AdminTeamAction::AutoJoin { team, role } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::team::set_auto_join_remote(
                                client,
                                &team,
                                &role,
                                output_format,
                            )
                            .await
                        })
                    })
                }
            },
            AdminAction::Slack { action } => match action {
                AdminSlackAction::Disconnect { principal } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_slack::disconnect_remote(
                                client,
                                &principal,
                                output_format,
                            )
                            .await
                        })
                    })
                }
                AdminSlackAction::RetireVault {
                    revoke_url,
                    client_id,
                    sealed_before,
                    execute,
                } => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin_slack::retire_vault_remote(
                            client,
                            temper_core::types::slack::SlackVaultRetireRequest {
                                revoke_url,
                                client_id,
                                sealed_before,
                                execute,
                            },
                            output_format,
                        )
                        .await
                    })
                }),
            },
            AdminAction::Connection { action } => match action {
                AdminConnectionAction::Provision {
                    provider,
                    name,
                    owner_team,
                    reach,
                    covers,
                } => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin_connection::provision_remote(
                            client,
                            &provider,
                            &name,
                            owner_team.as_deref(),
                            reach.as_deref(),
                            covers.as_deref(),
                            output_format,
                        )
                        .await
                    })
                }),
                AdminConnectionAction::List { include_revoked } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_connection::list_remote(
                                client,
                                include_revoked,
                                output_format,
                            )
                            .await
                        })
                    })
                }
                AdminConnectionAction::Show { id } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_connection::show_remote(
                                client,
                                &id,
                                output_format,
                            )
                            .await
                        })
                    })
                }
                AdminConnectionAction::AttachCredential {
                    id,
                    broker,
                    connector,
                    installation,
                } => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin_connection::attach_credential_remote(
                            client,
                            &id,
                            &broker,
                            &connector,
                            installation.as_deref(),
                            output_format,
                        )
                        .await
                    })
                }),
                AdminConnectionAction::SetWebhooks { id, events } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_connection::set_webhook_events_remote(
                                client,
                                &id,
                                events,
                                output_format,
                            )
                            .await
                        })
                    })
                }
                AdminConnectionAction::SetTools { id, tools } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_connection::set_tool_manifest_remote(
                                client,
                                &id,
                                tools,
                                output_format,
                            )
                            .await
                        })
                    })
                }
                AdminConnectionAction::Revoke { id } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_connection::revoke_remote(
                                client,
                                &id,
                                output_format,
                            )
                            .await
                        })
                    })
                }
                AdminConnectionAction::GrantReach {
                    id,
                    team,
                    affirm_reach,
                } => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin_connection::grant_reach_remote(
                            client,
                            &id,
                            &team,
                            affirm_reach,
                            output_format,
                        )
                        .await
                    })
                }),
                AdminConnectionAction::RevokeReach { id, team } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_connection::revoke_reach_remote(
                                client,
                                &id,
                                &team,
                                output_format,
                            )
                            .await
                        })
                    })
                }
            },
            AdminAction::Subscription { action } => match action {
                AdminSubscriptionAction::Create {
                    subscriber_table,
                    subscriber_id,
                    authoring_team_id,
                    connection_id,
                    selector,
                } => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin_subscription::create_remote(
                            client,
                            &subscriber_table,
                            &subscriber_id,
                            &authoring_team_id,
                            &connection_id,
                            &selector,
                            output_format,
                        )
                        .await
                    })
                }),
                AdminSubscriptionAction::List {
                    include_revoked,
                    connection_id,
                } => temper_cli::actions::runtime::with_client(|client| {
                    Box::pin(async move {
                        temper_cli::commands::admin_subscription::list_remote(
                            client,
                            include_revoked,
                            connection_id.as_deref(),
                            output_format,
                        )
                        .await
                    })
                }),
                AdminSubscriptionAction::Show { id } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_subscription::show_remote(
                                client,
                                &id,
                                output_format,
                            )
                            .await
                        })
                    })
                }
                AdminSubscriptionAction::Revoke { id } => {
                    temper_cli::actions::runtime::with_client(|client| {
                        Box::pin(async move {
                            temper_cli::commands::admin_subscription::revoke_remote(
                                client,
                                &id,
                                output_format,
                            )
                            .await
                        })
                    })
                }
            },
        },
        Commands::Auth { action } => match action {
            AuthAction::Login => temper_cli::commands::auth::login(output_format),
            AuthAction::Token { provider } => {
                temper_cli::commands::auth::token(&provider, output_format)
            }
            AuthAction::Logout => temper_cli::commands::auth::logout(output_format),
            AuthAction::Status => temper_cli::commands::auth::status(output_format),
            AuthAction::ExportToken => temper_cli::commands::auth::export_token(),
            AuthAction::RequestAccess { message } => {
                temper_cli::commands::auth::request_access(message.as_deref())
            }
            AuthAction::WithdrawRequest => {
                temper_cli::commands::auth::withdraw_request(output_format)
            }
            AuthAction::Settings => temper_cli::commands::auth::settings(output_format),
            AuthAction::RequestReview { message } => {
                temper_cli::commands::auth::request_review(message.as_deref())
            }
        },
        Commands::Slack { action } => match action {
            SlackAction::Disconnect => temper_cli::actions::runtime::with_client(|client| {
                Box::pin(async move {
                    temper_cli::commands::slack::disconnect_remote(client, output_format).await
                })
            }),
        },
        // Config is loaded per-arm rather than once above the match, so that `emit` provably
        // never touches it. The MCP projection is config-free by design — that is what makes it
        // committable — and `config::load` ERRORS when ~/.config/temper/config.toml is absent, so
        // a shared load would make the drift gate depend on a developer's local config existing.
        // CI has none. Structural, not a comment: there is no config in scope in that arm.
        Commands::Skill { action } => match action {
            SkillAction::Emit { path } => {
                let dir = std::path::PathBuf::from(path);
                let written = temper_cli::commands::skill::emit_agent_skills(&dir)?;
                // The count line stays, on stderr: `check-skills-drift.sh` reads "Emitted N skill
                // files" from the emit's combined output to refuse an emit that wrote nothing.
                temper_cli::output::success_err(format!(
                    "Emitted {} skill files: {}",
                    written.len(),
                    dir.display()
                ));
                temper_cli::output::plain(temper_cli::format::render(
                    &serde_json::json!({ "path": dir.display().to_string(), "written": written }),
                    output_format,
                )?);
                Ok(())
            }
            SkillAction::Generate { include_admin } => {
                let config = temper_cli::config::load(cli.vault.as_deref())?;
                let content = temper_cli::commands::skill::generate(&config, include_admin)?;
                print!("{}", content);
                Ok(())
            }
            SkillAction::Install {
                path,
                target,
                include_admin,
            } => {
                let config = temper_cli::config::load(cli.vault.as_deref())?;
                let home = dirs::home_dir().ok_or_else(|| {
                    temper_cli::error::TemperError::Config(
                        "cannot determine home directory".to_string(),
                    )
                })?;
                let skill_dir = if let Some(p) = path {
                    std::path::PathBuf::from(p)
                } else {
                    target.default_skill_dir(&home)
                };
                let report = temper_cli::commands::skill::install(
                    &config,
                    &skill_dir,
                    target,
                    include_admin,
                )?;
                // One document: the install report, with the directory it wrote and whether
                // anything changed. `up_to_date` keeps the old "already up to date" reading: no
                // skill file was rewritten (removals are listed on their own).
                temper_cli::output::plain(temper_cli::format::render(
                    &serde_json::json!({
                        "skill_dir": skill_dir.display().to_string(),
                        "up_to_date": report.changed.is_empty(),
                        "total": report.total,
                        "changed": report.changed,
                        "removed_legacy": report.removed_legacy,
                        "removed_retired": report.removed_retired,
                        "removed_admin": report.removed_admin,
                    }),
                    output_format,
                )?);
                Ok(())
            }
            SkillAction::Check { target } => {
                let config = temper_cli::config::load(cli.vault.as_deref())?;
                temper_cli::commands::skill::check(&config, target, output_format)
            }
        },
        Commands::Memory { action } => match action {
            MemoryAction::Status => {
                let config = temper_cli::config::load_global_config()?;
                let rt = tokio::runtime::Runtime::new().map_err(|e| {
                    temper_cli::error::TemperError::Api(format!("tokio runtime: {e}"))
                })?;
                rt.block_on(temper_cli::commands::memory::status(&config, output_format))
            }
            MemoryAction::Emit { path } => {
                let config = temper_cli::config::load_global_config()?;
                match temper_cli::commands::memory::emit::emit_outcome(config.memory.as_ref()) {
                    temper_cli::commands::memory::emit::EmitOutcome::NotConfigured { reason } => {
                        temper_cli::output::warning(reason);
                        Ok(())
                    }
                    temper_cli::commands::memory::emit::EmitOutcome::Configured => {
                        let rt = tokio::runtime::Runtime::new().map_err(|e| {
                            temper_cli::error::TemperError::Api(format!("tokio runtime: {e}"))
                        })?;
                        let written = rt.block_on(temper_cli::commands::memory::emit(
                            &config,
                            path.as_deref(),
                        ))?;
                        let paths: Vec<String> =
                            written.iter().map(|p| p.display().to_string()).collect();
                        temper_cli::output::plain(temper_cli::format::render(
                            &serde_json::json!({ "written": paths }),
                            output_format,
                        )?);
                        Ok(())
                    }
                }
            }
            MemoryAction::Migrate {
                cohort,
                context,
                dry_run,
                unattended,
            } => {
                let global = temper_cli::config::load_global_config()?;
                let config = temper_cli::config::load(cli.vault.as_deref())?;
                let report = temper_cli::commands::memory::migrate::migrate(
                    &global,
                    &config,
                    temper_cli::commands::memory::migrate::MigrateArgs {
                        cohort: &cohort,
                        context: context.as_deref(),
                        dry_run,
                        unattended,
                        format: output_format,
                    },
                )?;
                println!("{}", temper_cli::format::render(&report, output_format)?);
                Ok(())
            }
            MemoryAction::Harvest {
                dry_run,
                unattended,
            } => {
                let global = temper_cli::config::load_global_config()?;
                let report =
                    temper_cli::commands::memory::harvest::harvest(&global, dry_run, unattended)?;
                println!("{}", temper_cli::format::render(&report, output_format)?);
                Ok(())
            }
            MemoryAction::Check { path } => {
                let config = temper_cli::config::load_global_config()?;
                match temper_cli::commands::memory::emit::emit_outcome(config.memory.as_ref()) {
                    temper_cli::commands::memory::emit::EmitOutcome::NotConfigured { reason } => {
                        temper_cli::output::warning(reason);
                        Ok(())
                    }
                    temper_cli::commands::memory::emit::EmitOutcome::Configured => {
                        let rt = tokio::runtime::Runtime::new().map_err(|e| {
                            temper_cli::error::TemperError::Api(format!("tokio runtime: {e}"))
                        })?;
                        let verdicts = rt.block_on(temper_cli::commands::memory::check(
                            &config,
                            path.as_deref(),
                        ))?;
                        // Every verdict is reported before the exit decision — one file's
                        // drift must not mask another's.
                        //
                        // stdout carries one document, `[{path, verdict}]`; the explanation for
                        // an absent or drifted index, and the diff, go to stderr.
                        let mut drifted = false;
                        let mut rows = Vec::with_capacity(verdicts.len());
                        for v in &verdicts {
                            let verdict = match &v.verdict {
                                temper_cli::commands::memory::check::DriftVerdict::Match => "match",
                                temper_cli::commands::memory::check::DriftVerdict::Absent => {
                                    "absent"
                                }
                                temper_cli::commands::memory::check::DriftVerdict::Drifted {
                                    ..
                                } => "drifted",
                            };
                            rows.push(serde_json::json!({
                                "path": v.path.display().to_string(),
                                "verdict": verdict,
                            }));
                        }
                        temper_cli::output::plain(temper_cli::format::render(
                            &rows,
                            output_format,
                        )?);
                        for v in &verdicts {
                            match &v.verdict {
                                temper_cli::commands::memory::check::DriftVerdict::Match => {}
                                temper_cli::commands::memory::check::DriftVerdict::Absent => {
                                    temper_cli::output::warning(format!(
                                        "No memory index on disk yet — run `temper memory emit`: {}",
                                        v.path.display()
                                    ));
                                }
                                temper_cli::commands::memory::check::DriftVerdict::Drifted {
                                    diff,
                                } => {
                                    drifted = true;
                                    temper_cli::output::error(format!(
                                        "Memory index has drifted from Temper: {}",
                                        v.path.display()
                                    ));
                                    temper_cli::output::plain_err(diff.clone());
                                }
                            }
                        }
                        if drifted {
                            // Drain here too: `process::exit` runs no destructors, and this
                            // arm is one of the counted exits, not an uncounted fifth.
                            temper_telemetry::shutdown_telemetry();
                            std::process::exit(1);
                        }
                        Ok(())
                    }
                }
            }
        },
        Commands::Pull { context } => {
            commands::pull::run(&context, cli.vault.as_deref(), output_format)
        }
        Commands::Config { action } => match action {
            ConfigAction::Edit => commands::config::edit(),
        },
        Commands::Query {
            plan,
            check,
            strict,
        } => {
            // Resolved at the call site, mirroring `resource create`/`update`: the actions layer
            // takes it as a parameter so the body-source precedence is testable without a terminal.
            use std::io::IsTerminal;
            let stdin_is_tty = std::io::stdin().is_terminal();
            commands::query_cmd::run(plan.as_deref(), check, strict, stdin_is_tty, output_format)
        }
        Commands::Search {
            query,
            context,
            cogmap,
            doc_type,
            limit,
            offset,
            within,
            text_only,
        } => {
            use temper_cli::actions::search as search_actions;
            // Resolve the query embedding at the call site, then bundle every
            // CLI-derived search field into `CliSearchArgs` for `run`.
            let embedding = if text_only {
                None
            } else {
                Some(search_actions::embed_query(&query)?)
            };
            commands::search_cmd::run(
                search_actions::CliSearchArgs {
                    query: &query,
                    embedding,
                    context: context.as_deref(),
                    cogmap: &cogmap,
                    doc_type: doc_type.as_deref(),
                    limit,
                    offset,
                    within: &within,
                },
                output_format,
            )
        }
        Commands::Edge { action } => temper_cli::commands::edge::run(action, output_format),
        Commands::Blob { action } => temper_cli::commands::blob::run(action, output_format),
        Commands::Cogmap { cmd } => match cmd {
            CogmapCmd::List {
                name_contains,
                team,
            } => commands::cogmap::list(name_contains.as_deref(), team.as_deref(), output_format),
            CogmapCmd::Show { cogmap } => commands::cogmap::show(&cogmap, output_format),
            CogmapCmd::Reconcile {
                r#ref,
                manifest,
                act,
            } => {
                commands::cogmap::reconcile(&r#ref, &manifest, act.into_act_input()?, output_format)
            }
            CogmapCmd::Create { manifest, name, id } => {
                commands::cogmap::create(&manifest, name.as_deref(), id.as_deref(), output_format)
            }
            CogmapCmd::Shape { cogmap, lens } => {
                commands::cogmap::shape(&cogmap, lens.as_deref(), output_format)
            }
            CogmapCmd::RegionMetrics { cogmap, lens } => {
                commands::cogmap::region_metrics(&cogmap, lens.as_deref(), output_format)
            }
            CogmapCmd::Analytics { cogmap } => commands::cogmap::analytics(&cogmap, output_format),
            CogmapCmd::Materialize { cogmap, threshold } => {
                commands::cogmap::materialize(&cogmap, threshold, output_format)
            }
            CogmapCmd::MaterializeDelta { cogmap, threshold } => {
                commands::cogmap::materialize_delta(&cogmap, threshold, output_format)
            }
            CogmapCmd::Bind { r#ref, team } => commands::cogmap::bind(&r#ref, &team, output_format),
            CogmapCmd::Unbind { r#ref, team } => {
                commands::cogmap::unbind(&r#ref, &team, output_format)
            }
            CogmapCmd::Grant {
                r#ref,
                to_profile,
                to_team,
                read,
                write,
                grant,
            } => commands::cogmap::grant(
                &r#ref,
                to_profile,
                to_team,
                temper_cli::actions::cogmap::Capabilities {
                    read,
                    write,
                    grant_cap: grant,
                },
                output_format,
            ),
            CogmapCmd::Revoke {
                r#ref,
                from_profile,
                from_team,
            } => commands::cogmap::revoke(&r#ref, from_profile, from_team, output_format),
        },
        Commands::Invocation { cmd } => match cmd {
            InvocationCmd::Open {
                cogmap,
                parent,
                trigger_kind,
            } => {
                commands::invocation::open(&cogmap, parent.as_deref(), &trigger_kind, output_format)
            }
            InvocationCmd::Close {
                invocation,
                disposition,
                outcome,
            } => commands::invocation::close(
                &invocation,
                disposition,
                outcome.as_deref(),
                output_format,
            ),
            InvocationCmd::Show { invocation } => {
                commands::invocation::show(&invocation, output_format)
            }
            InvocationCmd::List { cogmap, status } => {
                commands::invocation::list(cogmap.as_deref(), status.as_deref(), output_format)
            }
        },
        Commands::Steward { cmd } => match cmd {
            StewardCmd::Delta { cogmap, threshold } => {
                commands::steward::delta(&cogmap, threshold, output_format)
            }
            StewardCmd::AdvanceWatermark {
                cogmap,
                event,
                boundary_fingerprint,
            } => commands::steward::advance_watermark(
                &cogmap,
                event.as_deref(),
                boundary_fingerprint,
                output_format,
            ),
            StewardCmd::Sweep { threshold } => commands::steward::sweep(threshold, output_format),
            StewardCmd::Candidates => commands::steward::candidates(output_format),
            StewardCmd::Dispatch {
                threshold,
                cap,
                correlation_id,
            } => commands::steward::dispatch(threshold, cap, correlation_id, output_format),
        },
        Commands::Auditor { cmd } => commands::auditor::run(cmd, output_format),
        Commands::Health => commands::health::run(output_format),
        Commands::Profile { action } => temper_cli::commands::profile::run(action, output_format),
        Commands::Graph { cmd } => commands::graph::run(cmd, output_format),
        Commands::Trail { kind, r#ref } => commands::trail::run(kind, &r#ref, output_format),
        Commands::Version {
            checksum,
            verify,
            online,
        } => temper_cli::commands::version::run(checksum, verify, online, output_format),
        Commands::Update {
            check,
            version,
            force,
        } => {
            // `update` raises a CLI-local `CliError` (install failures never
            // belong in the shared `TemperError`), so render + exit here rather
            // than laundering it back through the `TemperError` return path.
            if let Err(e) = temper_cli::commands::update::run(check, version, force, output_format)
            {
                if output_format == OutputFormat::Json {
                    let payload = temper_cli::error::render_cli_error_payload(&e);
                    println!("{payload}");
                } else {
                    temper_cli::output::error(format!("temper: {e}"));
                }
                // Drain here too: `process::exit` runs no destructors, and this arm is one of the
                // four exits, not one of the two the invariant originally claimed.
                temper_telemetry::shutdown_telemetry();
                std::process::exit(1);
            }
            Ok(())
        }
    }
}
