use std::process::ExitCode;

use anyhow::Context;
use clap::{CommandFactory, Parser};

use crate::cli::{
    BuildTarget, ChangelogCommands, Cli, Commands, ConfigCommands, EnvCommands, EnvFileCommands,
    EnvImageCommands, EnvMountCommands, UpstreamCommands,
};

pub mod apt;
pub mod build;
pub mod build_intent;
pub mod changelog;
pub mod changes;
pub mod cli;
pub mod config;
pub mod control;
pub mod data_dir;
pub mod distro_info;
pub mod driver;
pub mod environment;
pub mod lint;
pub mod output;
pub mod output_dir;
pub mod package;
pub mod requests;
pub mod sign;
pub mod subprocess;
pub mod test;
pub mod time;
pub mod upload;
pub mod upstream;

fn main() -> ExitCode {
    let cli = Cli::parse();
    output::init_color(cli.color);
    output::init_verbose(cli.verbose);
    let result = match &cli.command {
        // Lint is synchronous (Rules run on their own rayon pool), so it does
        // not pay for a tokio runtime with a worker per core.
        Commands::Lint(args) => lint_command(&cli, args),
        _ => {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("failed to build the tokio runtime");
            runtime.block_on(run(cli))
        }
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error:?}");
            ExitCode::FAILURE
        }
    }
}

fn lint_command(cli: &Cli, args: &cli::LintSubcommandArgs) -> anyhow::Result<ExitCode> {
    if !args.subjects.is_empty() && args.common.source_dir.is_some() {
        anyhow::bail!("cannot specify both a subject path and --source-dir");
    }
    if let Some(dir) = &args.include_dir {
        lint::data::set_include_dir(dir.clone());
    }
    let subjects = if args.subjects.is_empty() {
        args.common.source_dir.clone().into_iter().collect()
    } else {
        args.subjects.clone()
    };
    let intent = lint::resolve_lint_intent(lint::LintIntentInput {
        fallback_dir: std::env::current_dir()?,
        subjects,
        config_file: cli.config.clone(),
        select: args.select.clone(),
        ignore: args.ignore.clone(),
        fail_on: args.fail_on.clone(),
        threads: args.threads,
        timings: args.timings,
        overrides: args.override_mode(),
    })?;
    let result = lint::run_lint(&intent).context("linting the package failed")?;
    for line in lint::format_diagnostic_lines(&result.diagnostics, intent.overrides) {
        println!("{line}");
    }
    println!("{}", lint::format_summary(&result.diagnostics));
    for line in lint::format_override_notes(&result, intent.overrides) {
        println!("{line}");
    }
    if let Some(timings) = &result.timings {
        println!("{}", lint::format_timings(timings));
    }
    println!(
        "{}",
        lint::format_finished(result.elapsed, result.rules, result.threads)
    );
    Ok(match result.outcome {
        lint::LintOutcome::Success => ExitCode::SUCCESS,
        lint::LintOutcome::PolicyFailure => ExitCode::from(1),
    })
}

fn upstream_fetch_command(
    current_dir: &std::path::Path,
    cli: &Cli,
    version: Option<String>,
    args: &cli::UpstreamFetchArgs,
) -> anyhow::Result<upstream::UpstreamFetchCommand> {
    Ok(upstream::UpstreamFetchCommand {
        source_dir: package::resolve_source_dir(current_dir, args.common.source_dir.as_deref())?,
        config_file: cli.config.clone(),
        version,
        from: args.from,
        repack: args.repack,
        signature_check: args.signature_check,
        verify_command: args.verify_command.clone(),
        force: args.force,
        dry_run: args.dry_run,
        output_dir: args.output_dir.clone(),
    })
}

async fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    let current_dir = std::env::current_dir()?;
    match &cli.command {
        Commands::Build(args) => {
            let (build_args, debug_symbols, kind, include_orig, run_test) = match &args.target {
                BuildTarget::Binary(binary_args) => (
                    &binary_args.build,
                    binary_args.debug_symbols,
                    build_intent::BuildKind::Binary,
                    None,
                    binary_args.test,
                ),
                BuildTarget::Source(source_args) => (
                    &source_args.build,
                    None,
                    build_intent::BuildKind::Source,
                    Some(source_args.include_orig),
                    Some(false),
                ),
            };
            build::build(build::BuildCommand {
                intent: build_intent::BuildIntentInput {
                    source_dir: package::resolve_package_dir(
                        &current_dir,
                        build_args.common.source_dir.as_deref(),
                    )?,
                    output_dir: build_args.output_dir.clone(),
                    config_file: cli.config.clone(),
                    driver: build_args.driver,
                    kind,
                    env: build_args.env.clone(),
                    persistent: build_args.environment.persistent,
                    incremental: build_args.incremental,
                    debug_symbols,
                    test: run_test,
                    sign: build_args.sign,
                    sign_overrides: build_args.signing.overrides(),
                    notify: build_args.notify.notify,
                    clean: build_args.clean,
                    source_sync: build_args.source_sync,
                    host_arch_variant: build_args.host_arch_variant.clone(),
                    apt_overrides: build_args.environment.apt_overrides(),
                    driver_overrides: build_args.environment.driver_overrides(),
                },
                distro: build_args.distro.clone(),
                include_orig,
                bare_ignore_release: build_args.bare_ignore_release,
                changes_options: build_args.changes_options.clone(),
                upload: build_args.upload.clone(),
            })
            .await?;
        }
        Commands::Environment(args) => match &args.command {
            EnvCommands::Launch(launch_args) => {
                environment::launch_environment(&current_dir, cli.config.as_deref(), launch_args)
                    .await?;
            }
            EnvCommands::List { kind, json } => {
                let config = config::Config::load(None, cli.config.as_deref())?;
                environment::list_environments(&config, *kind, *json).await?;
            }
            EnvCommands::Status {
                target,
                json,
                common,
            } => {
                environment::status_environment(
                    &current_dir,
                    cli.config.as_deref(),
                    target,
                    common.source_dir.as_deref(),
                    *json,
                )
                .await?;
            }
            EnvCommands::Start {
                target,
                startup_ready,
                common,
            } => {
                environment::start_environment(
                    &current_dir,
                    cli.config.as_deref(),
                    target,
                    common.source_dir.as_deref(),
                    startup_ready,
                )
                .await?;
            }
            EnvCommands::Stop { target, common } => {
                environment::stop_environment(
                    &current_dir,
                    cli.config.as_deref(),
                    target,
                    common.source_dir.as_deref(),
                )
                .await?;
            }
            EnvCommands::Keep {
                target,
                json,
                common,
            } => {
                environment::keep_environment(
                    &current_dir,
                    cli.config.as_deref(),
                    target,
                    common.source_dir.as_deref(),
                    *json,
                )
                .await?;
            }
            EnvCommands::Clean => {
                let config = config::Config::load(None, cli.config.as_deref())?;
                environment::clean_environments(&config).await?;
            }
            EnvCommands::Rm { ids, force } => {
                let config = config::Config::load(None, cli.config.as_deref())?;
                environment::remove_environments(&config, ids, *force).await?;
            }
            EnvCommands::Shell {
                target,
                user,
                cwd,
                common,
            } => {
                let code = environment::commands::shell_environment(
                    &current_dir,
                    cli.config.as_deref(),
                    target,
                    common.source_dir.as_deref(),
                    user.as_deref(),
                    cwd.as_deref(),
                )
                .await?;
                return Ok(ExitCode::from(u8::try_from(code).unwrap_or(u8::MAX)));
            }
            EnvCommands::Exec {
                target,
                user,
                cwd,
                env: env_vars,
                env_files,
                command,
                common,
            } => {
                let code = environment::commands::exec_environment(
                    &current_dir,
                    cli.config.as_deref(),
                    target,
                    common.source_dir.as_deref(),
                    user.as_deref(),
                    cwd.as_deref(),
                    env_vars,
                    env_files,
                    command,
                )
                .await?;
                return Ok(ExitCode::from(u8::try_from(code).unwrap_or(u8::MAX)));
            }
            EnvCommands::File(file_args) => match &file_args.command {
                EnvFileCommands::Push {
                    target,
                    local,
                    remote,
                    recursive,
                    user,
                    common,
                } => {
                    environment::push_file_environment(
                        &current_dir,
                        cli.config.as_deref(),
                        target,
                        common.source_dir.as_deref(),
                        local,
                        remote,
                        *recursive,
                        user.as_deref(),
                    )
                    .await?;
                }
                EnvFileCommands::Pull {
                    target,
                    remote,
                    local,
                    recursive,
                    common,
                } => {
                    environment::pull_file_environment(
                        &current_dir,
                        cli.config.as_deref(),
                        target,
                        common.source_dir.as_deref(),
                        remote,
                        local,
                        *recursive,
                    )
                    .await?;
                }
            },
            EnvCommands::Mount(mount_args) => match &mount_args.command {
                EnvMountCommands::Add {
                    target,
                    name,
                    host_path,
                    container_path,
                    ro,
                    common,
                } => {
                    environment::add_mount_environment(
                        &current_dir,
                        cli.config.as_deref(),
                        target,
                        common.source_dir.as_deref(),
                        name,
                        host_path,
                        container_path,
                        *ro,
                    )
                    .await?;
                }
                EnvMountCommands::Rm {
                    target,
                    name,
                    common,
                } => {
                    environment::remove_mount_environment(
                        &current_dir,
                        cli.config.as_deref(),
                        target,
                        common.source_dir.as_deref(),
                        name,
                    )
                    .await?;
                }
                EnvMountCommands::List {
                    target,
                    json,
                    common,
                } => {
                    environment::list_mounts_environment(
                        &current_dir,
                        cli.config.as_deref(),
                        target,
                        common.source_dir.as_deref(),
                        *json,
                    )
                    .await?;
                }
            },
            EnvCommands::Publish {
                target,
                image_name,
                force,
                common,
            } => {
                environment::publish_environment(
                    &current_dir,
                    cli.config.as_deref(),
                    target,
                    common.source_dir.as_deref(),
                    image_name,
                    *force,
                )
                .await?;
            }
            EnvCommands::Image(image_args) => match &image_args.command {
                EnvImageCommands::Build(build_args) => {
                    environment::build_image(&current_dir, cli.config.as_deref(), build_args)
                        .await?;
                }
                EnvImageCommands::List { driver, json, lxd } => {
                    environment::list_images(cli.config.as_deref(), *driver, lxd, *json).await?;
                }
                EnvImageCommands::Rm { name, driver, lxd } => {
                    environment::remove_image(cli.config.as_deref(), name, *driver, lxd).await?;
                }
            },
        },
        Commands::Test(args) => {
            let intent = test::resolve_test_intent(test::TestIntentInput {
                source_dir: package::resolve_package_dir(
                    &current_dir,
                    args.common.source_dir.as_deref(),
                )?,
                config_file: cli.config.clone(),
                driver: args.driver,
                env: args.env.clone(),
                persistent: args.environment.persistent,
                notify: args.notify.notify,
                strict: args.strict,
                changes: args.changes.clone(),
                allow_host_test: args.allow_host_test,
                distro: args.distro.clone(),
                controller_location: args.controller_location,
                launch_command: args.launch_command.clone(),
                controller_driver: args.controller_driver,
                controller_image: args.controller_image.clone(),
                capabilities: args.capabilities.clone(),
                test_names: args.test_names.clone(),
                shell_fail: args.shell_fail,
                shell: args.shell,
                extra_args: args.extra_args.clone(),
                apt_overrides: args.environment.apt_overrides(),
                driver_overrides: args.environment.driver_overrides(),
            })?;

            let outcome = test::run_test(&intent)
                .await
                .context("running tests failed")?;
            return Ok(match outcome {
                test::TestOutcome::Passed => ExitCode::SUCCESS,
                test::TestOutcome::Failed => ExitCode::from(1),
                test::TestOutcome::StrictFailure => ExitCode::from(2),
            });
        }
        Commands::AutopkgtestVirt(args) => {
            let code =
                test::autopkgtest_virt::run_autopkgtest_virt_cli(cli.config.as_deref(), args)
                    .await?;
            return Ok(ExitCode::from(u8::try_from(code).unwrap_or(u8::MAX)));
        }
        Commands::Lint(args) => return lint_command(&cli, args),
        Commands::Upload(args) => {
            upload::upload(upload::UploadIntent {
                source_dir: package::resolve_source_dir(
                    &current_dir,
                    args.common.source_dir.as_deref(),
                )?,
                config_file: cli.config.clone(),
                target: args.target.clone(),
                method: args.method,
                server: args.server.clone(),
                incoming: args.incoming.clone(),
                login: args.login.clone(),
                port: args.port,
                hooks: args.hooks,
                force: args.force,
                sign: args.sign,
                notify: args.notify.notify,
                include_orig: args.include_orig,
                changes: args.changes.clone(),
            })?;
        }
        Commands::Sign(args) => {
            sign::sign(sign::SignIntent {
                source_dir: package::resolve_source_dir(
                    &current_dir,
                    args.common.source_dir.as_deref(),
                )?,
                config_file: cli.config.clone(),
                mode: args.mode,
                overrides: args.signing.overrides(),
                notify: args.notify.notify,
                output_dir: args.output_dir.clone(),
                file: args.file.clone(),
            })?;
        }
        Commands::Config(args) => {
            let (command, common) = match &args.command {
                ConfigCommands::Show(show_args) => {
                    (config::ConfigCommandKind::Show, &show_args.common)
                }
                ConfigCommands::Get(get_args) => (
                    config::ConfigCommandKind::Get {
                        key: get_args.key.clone(),
                    },
                    &get_args.common,
                ),
                ConfigCommands::Set(set_args) => (
                    config::ConfigCommandKind::Set {
                        key: set_args.key.clone(),
                        value: set_args.value.clone(),
                        global: set_args.global,
                    },
                    &set_args.common,
                ),
            };
            config::run_config(config::ConfigCommand {
                source_dir: package::resolve_source_dir(
                    &current_dir,
                    common.source_dir.as_deref(),
                )?,
                config_file: cli.config.clone(),
                command,
            })?;
        }
        Commands::Upstream(args) => match &args.command {
            UpstreamCommands::List(list_args) => {
                upstream::list(upstream::UpstreamListCommand {
                    source_dir: package::resolve_source_dir(
                        &current_dir,
                        list_args.common.source_dir.as_deref(),
                    )?,
                    config_file: cli.config.clone(),
                    all: list_args.all,
                    previous: list_args.previous,
                })
                .await?;
            }
            UpstreamCommands::Fetch(fetch_args) => {
                upstream::fetch(upstream_fetch_command(
                    &current_dir,
                    &cli,
                    fetch_args.version.clone(),
                    &fetch_args.fetch,
                )?)
                .await?;
            }
            UpstreamCommands::Switch(switch_args) => {
                upstream::switch(upstream_fetch_command(
                    &current_dir,
                    &cli,
                    Some(switch_args.version.clone()),
                    &switch_args.fetch,
                )?)
                .await?;
            }
        },
        Commands::Changelog(args) => match &args.command {
            ChangelogCommands::New(new_args) => {
                changelog::new_entry(changelog::ChangelogNewCommand {
                    source_dir: package::resolve_source_dir(
                        &current_dir,
                        new_args.common.source_dir.as_deref(),
                    )?,
                })?;
            }
        },
        Commands::Version {} => {
            let cmd = Cli::command();
            println!("{}", cmd.render_version());
        }
    }

    Ok(ExitCode::SUCCESS)
}
