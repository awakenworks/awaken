// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: The CLI parser admits first installation and legacy adoption only through complete
// @formal reason: explicit switch/reference pairs while ordinary migration carries no bind authority; this
// @formal reason: is an assembly product-requirement classification, not a direct formal-proof claim.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ServiceArgs {
    pub config_path: Option<std::path::PathBuf>,
    pub port: Option<u16>,
    pub data_dir: Option<std::path::PathBuf>,
    pub no_browser: bool,
    pub identity_mode: Option<awaken_control::ManagementIdentityMode>,
    pub cloud_models: Option<crate::config::CloudModelMode>,
    pub sandbox: Option<awaken_deployment_config::SandboxTier>,
    pub workdir: Option<std::path::PathBuf>,
    pub container_image: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConsoleArgs {
    pub service: ServiceArgs,
    pub token_file: Option<std::path::PathBuf>,
    pub path: String,
}

/// One validated operator migration request shared by the product and
/// role-specific binaries. Each reference is present only when the operator
/// supplied its complete explicit authorization pair.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DatabaseMigrateArgs {
    pub config_path: Option<std::path::PathBuf>,
    /// The same persistent data root override `awaken --data-dir` accepts, so a
    /// migration addresses exactly the installation that process uses.
    pub data_dir: Option<std::path::PathBuf>,
    pub initialization_reference: Option<String>,
    pub adoption_reference: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    Console(ConsoleArgs),
    AllInOne(ServiceArgs),
    Control(ServiceArgs),
    Coordinator(ServiceArgs),
    ControlIamProfile,
    ControlIamRuntimeProfile,
    ControlHostedRuntimeRouteProfile,
    DatabaseMigrate(DatabaseMigrateArgs),
    Data(crate::local_data_ops::DataCommand),
    Config {
        json: bool,
        config_path: Option<std::path::PathBuf>,
        sandbox: Option<awaken_deployment_config::SandboxTier>,
        workdir: Option<std::path::PathBuf>,
        container_image: Option<String>,
    },
    Doctor {
        json: bool,
        config_path: Option<std::path::PathBuf>,
        sandbox: Option<awaken_deployment_config::SandboxTier>,
        workdir: Option<std::path::PathBuf>,
        container_image: Option<String>,
    },
    DoctorAcp {
        json: bool,
        probe: bool,
        config_path: Option<std::path::PathBuf>,
    },
    Version,
    Help,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServiceBinaryCommand {
    Serve(ServiceArgs),
    DatabaseMigrate(DatabaseMigrateArgs),
    Help,
}

pub fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
    let mut args = args.into_iter().collect::<Vec<_>>();
    if args.is_empty() {
        return Ok(Command::AllInOne(ServiceArgs::default()));
    }
    if args[0].starts_with("--") && !matches!(args[0].as_str(), "--help" | "--version") {
        if args.iter().any(|arg| is_help(arg)) {
            return Ok(Command::Help);
        }
        return parse_service_args(&args).map(Command::AllInOne);
    }
    let command = args.remove(0);
    match command.as_str() {
        "all-in-one" if args.iter().any(|arg| is_help(arg)) => Ok(Command::Help),
        "all-in-one" => parse_service_args(&args).map(Command::AllInOne),
        "console" if args.iter().any(|arg| is_help(arg)) => Ok(Command::Help),
        "console" => parse_console_args(&args).map(Command::Console),
        "control" => parse_control_args(&args),
        "coordinator" if args.iter().any(|arg| is_help(arg)) => Ok(Command::Help),
        "coordinator" => parse_service_args(&args).map(Command::Coordinator),
        "database" => parse_database_args(&args),
        "data" => parse_data_args(&args),
        "config" => parse_config_args(&args),
        "doctor" => parse_doctor_args(&args),
        "version" | "-V" | "--version" if args.is_empty() => Ok(Command::Version),
        "help" | "-h" | "--help" if args.is_empty() => Ok(Command::Help),
        other => Err(format!("unknown command {other:?}; run `awaken --help`")),
    }
}

fn parse_console_args(args: &[String]) -> Result<ConsoleArgs, String> {
    let mut service = Vec::new();
    let mut token_file = None;
    let mut path = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(a, b)| (a, Some(b)));
        if matches!(flag, "--path" | "--token-file") {
            let value = if let Some(value) = inline {
                value
            } else {
                index += 1;
                args.get(index)
                    .map(String::as_str)
                    .ok_or_else(|| format!("{flag} requires a value"))?
            };
            let value = parse_exact_value(Some(value), flag)?;
            match flag {
                "--path" if path.is_none() => path = Some(value),
                "--token-file" if token_file.is_none() => token_file = Some(value.into()),
                _ => return Err(format!("duplicate console option {flag}")),
            }
        } else {
            service.push(arg.clone());
        }
        index += 1;
    }
    Ok(ConsoleArgs {
        service: parse_service_args(&service)?,
        token_file,
        path: path.unwrap_or_else(|| "/".into()),
    })
}

fn parse_control_args(args: &[String]) -> Result<Command, String> {
    if args == ["iam", "profile"] {
        return Ok(Command::ControlIamProfile);
    }
    if args == ["iam", "profile", "runtime"] {
        return Ok(Command::ControlIamRuntimeProfile);
    }
    if args == ["surface", "profile", "runtime"] {
        return Ok(Command::ControlHostedRuntimeRouteProfile);
    }
    if args.first().is_some_and(|arg| arg == "iam") {
        return Err("control iam requires `profile` or `profile runtime` exactly".to_owned());
    }
    if args.first().is_some_and(|arg| arg == "surface") {
        return Err("control surface requires `profile runtime` exactly".to_owned());
    }
    if args.iter().any(|arg| is_help(arg)) {
        return Ok(Command::Help);
    }
    parse_service_args(args).map(Command::Control)
}

fn parse_doctor_args(args: &[String]) -> Result<Command, String> {
    if args.first().is_some_and(|subject| subject == "acp") {
        let options = &args[1..];
        if options.iter().any(|arg| is_help(arg)) {
            return Ok(Command::Help);
        }
        let probe = options.iter().any(|option| option == "--probe");
        let remaining: Vec<_> = options
            .iter()
            .filter(|option| *option != "--probe")
            .cloned()
            .collect();
        return parse_config_args(&remaining).map(|command| match command {
            Command::Config {
                json,
                config_path,
                sandbox: None,
                workdir: None,
                container_image: None,
            } => Ok(Command::DoctorAcp {
                json,
                probe,
                config_path,
            }),
            Command::Config { .. } => Err(
                "--sandbox, --no-sandbox, --workdir, and --container-image are not accepted by `doctor acp`"
                    .into(),
            ),
            Command::Help => Ok(Command::Help),
            _ => unreachable!("config parser returns only Config or Help"),
        })?;
    }
    parse_config_args(args).map(|command| match command {
        Command::Config {
            json,
            config_path,
            sandbox,
            workdir,
            container_image,
        } => Command::Doctor {
            json,
            config_path,
            sandbox,
            workdir,
            container_image,
        },
        Command::Help => Command::Help,
        _ => unreachable!("config parser returns only Config or Help"),
    })
}

fn parse_service_args(args: &[String]) -> Result<ServiceArgs, String> {
    let mut parsed = ServiceArgs::default();
    let mut explicit_sandbox: Option<awaken_deployment_config::SandboxTier> = None;
    let mut no_sandbox = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--no-browser" => parsed.no_browser = true,
            "--no-sandbox" => {
                no_sandbox = true;
            }
            "--sandbox" => {
                index += 1;
                let tier = parse_sandbox_tier(args.get(index).map(String::as_str))?;
                apply_explicit_sandbox(&mut explicit_sandbox, tier)?;
            }
            value if value.starts_with("--sandbox=") => {
                let tier = parse_sandbox_tier(Some(&value[10..]))?;
                apply_explicit_sandbox(&mut explicit_sandbox, tier)?;
            }
            "--workdir" => {
                index += 1;
                let path = parse_path(args.get(index).map(String::as_str), "--workdir")?;
                if parsed.workdir.replace(path).is_some() {
                    return Err("duplicate option --workdir".to_owned());
                }
            }
            value if value.starts_with("--workdir=") => {
                let path = parse_path(Some(&value[10..]), "--workdir")?;
                if parsed.workdir.replace(path).is_some() {
                    return Err("duplicate option --workdir".to_owned());
                }
            }
            "--container-image" => {
                index += 1;
                let image =
                    parse_exact_value(args.get(index).map(String::as_str), "--container-image")?;
                if parsed.container_image.replace(image).is_some() {
                    return Err("duplicate option --container-image".to_owned());
                }
            }
            value if value.starts_with("--container-image=") => {
                let image = parse_exact_value(Some(&value[18..]), "--container-image")?;
                if parsed.container_image.replace(image).is_some() {
                    return Err("duplicate option --container-image".to_owned());
                }
            }
            "--identity-mode" => {
                index += 1;
                parsed.identity_mode =
                    Some(parse_identity_mode(args.get(index).map(String::as_str))?);
            }
            value if value.starts_with("--identity-mode=") => {
                parsed.identity_mode = Some(parse_identity_mode(Some(&value[16..]))?);
            }
            "--cloud-models" => {
                index += 1;
                parsed.cloud_models =
                    Some(parse_cloud_models(args.get(index).map(String::as_str))?);
            }
            value if value.starts_with("--cloud-models=") => {
                parsed.cloud_models = Some(parse_cloud_models(Some(&value[15..]))?);
            }
            "--config" => {
                index += 1;
                parsed.config_path =
                    Some(parse_path(args.get(index).map(String::as_str), "--config")?);
            }
            value if value.starts_with("--config=") => {
                parsed.config_path = Some(parse_path(Some(&value[9..]), "--config")?);
            }
            "--port" => {
                index += 1;
                parsed.port = Some(parse_port(args.get(index).map(String::as_str))?);
            }
            value if value.starts_with("--port=") => {
                parsed.port = Some(parse_port(Some(&value[7..]))?);
            }
            "--data-dir" => {
                index += 1;
                parsed.data_dir = Some(parse_path(
                    args.get(index).map(String::as_str),
                    "--data-dir",
                )?);
            }
            value if value.starts_with("--data-dir=") => {
                parsed.data_dir = Some(parse_path(Some(&value[11..]), "--data-dir")?);
            }
            other => return Err(format!("unexpected argument {other:?}")),
        }
        index += 1;
    }
    parsed.sandbox = resolve_cli_sandbox_flags(explicit_sandbox, no_sandbox)?;
    Ok(parsed)
}

fn parse_config_args(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|arg| is_help(arg)) {
        return Ok(Command::Help);
    }
    let mut json = false;
    let mut config_path = None;
    let mut explicit_sandbox: Option<awaken_deployment_config::SandboxTier> = None;
    let mut no_sandbox = false;
    let mut workdir = None;
    let mut container_image = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => json = true,
            "--no-sandbox" => {
                no_sandbox = true;
            }
            "--sandbox" => {
                index += 1;
                let tier = parse_sandbox_tier(args.get(index).map(String::as_str))?;
                apply_explicit_sandbox(&mut explicit_sandbox, tier)?;
            }
            value if value.starts_with("--sandbox=") => {
                let tier = parse_sandbox_tier(Some(&value[10..]))?;
                apply_explicit_sandbox(&mut explicit_sandbox, tier)?;
            }
            "--workdir" => {
                index += 1;
                let path = parse_path(args.get(index).map(String::as_str), "--workdir")?;
                if workdir.replace(path).is_some() {
                    return Err("duplicate option --workdir".to_owned());
                }
            }
            value if value.starts_with("--workdir=") => {
                let path = parse_path(Some(&value[10..]), "--workdir")?;
                if workdir.replace(path).is_some() {
                    return Err("duplicate option --workdir".to_owned());
                }
            }
            "--container-image" => {
                index += 1;
                let image =
                    parse_exact_value(args.get(index).map(String::as_str), "--container-image")?;
                if container_image.replace(image).is_some() {
                    return Err("duplicate option --container-image".to_owned());
                }
            }
            value if value.starts_with("--container-image=") => {
                let image = parse_exact_value(Some(&value[18..]), "--container-image")?;
                if container_image.replace(image).is_some() {
                    return Err("duplicate option --container-image".to_owned());
                }
            }
            "--config" => {
                index += 1;
                config_path = Some(parse_path(args.get(index).map(String::as_str), "--config")?);
            }
            value if value.starts_with("--config=") => {
                config_path = Some(parse_path(Some(&value[9..]), "--config")?);
            }
            other => return Err(format!("unexpected config argument {other:?}")),
        }
        index += 1;
    }
    let sandbox = resolve_cli_sandbox_flags(explicit_sandbox, no_sandbox)?;
    Ok(Command::Config {
        json,
        config_path,
        sandbox,
        workdir,
        container_image,
    })
}

fn parse_database_args(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|arg| is_help(arg)) {
        return Ok(Command::Help);
    }
    let Some((subcommand, args)) = args.split_first() else {
        return Err("database requires the `migrate` subcommand".to_owned());
    };
    if subcommand != "migrate" {
        return Err("database requires the `migrate` subcommand".to_owned());
    }
    let mut config_path = None;
    let mut data_dir = None;
    let mut initialize_installation = false;
    let mut initialization_reference = None;
    let mut adopt_unbound_existing = false;
    let mut adoption_reference = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--config" => {
                index += 1;
                config_path = Some(parse_path(args.get(index).map(String::as_str), "--config")?);
            }
            value if value.starts_with("--config=") => {
                config_path = Some(parse_path(Some(&value[9..]), "--config")?);
            }
            "--data-dir" => {
                index += 1;
                data_dir = Some(parse_path(
                    args.get(index).map(String::as_str),
                    "--data-dir",
                )?);
            }
            value if value.starts_with("--data-dir=") => {
                data_dir = Some(parse_path(Some(&value[11..]), "--data-dir")?);
            }
            "--initialize-installation" if !initialize_installation => {
                initialize_installation = true;
            }
            "--initialize-installation" => {
                return Err("--initialize-installation may be supplied only once".into());
            }
            "--initialization-reference" if initialization_reference.is_none() => {
                index += 1;
                initialization_reference = Some(parse_exact_value(
                    args.get(index).map(String::as_str),
                    "--initialization-reference",
                )?);
            }
            value
                if value.starts_with("--initialization-reference=")
                    && initialization_reference.is_none() =>
            {
                initialization_reference = Some(parse_exact_value(
                    Some(&value[27..]),
                    "--initialization-reference",
                )?);
            }
            value if value.starts_with("--initialization-reference=") => {
                return Err(format!("duplicate database migrate argument {value:?}"));
            }
            "--adopt-unbound-existing" if !adopt_unbound_existing => {
                adopt_unbound_existing = true;
            }
            "--adopt-unbound-existing" => {
                return Err("--adopt-unbound-existing may be supplied only once".into());
            }
            "--adoption-reference" if adoption_reference.is_none() => {
                index += 1;
                adoption_reference = Some(parse_exact_value(
                    args.get(index).map(String::as_str),
                    "--adoption-reference",
                )?);
            }
            value if value.starts_with("--adoption-reference=") && adoption_reference.is_none() => {
                adoption_reference = Some(parse_exact_value(
                    Some(&value[21..]),
                    "--adoption-reference",
                )?);
            }
            value if value.starts_with("--adoption-reference=") => {
                return Err(format!("duplicate database migrate argument {value:?}"));
            }
            other => return Err(format!("unexpected database migrate argument {other:?}")),
        }
        index += 1;
    }
    let initialization_reference = complete_authorization_pair(
        initialize_installation,
        initialization_reference,
        "--initialize-installation",
        "--initialization-reference",
    )?;
    let adoption_reference = complete_authorization_pair(
        adopt_unbound_existing,
        adoption_reference,
        "--adopt-unbound-existing",
        "--adoption-reference",
    )?;
    Ok(Command::DatabaseMigrate(DatabaseMigrateArgs {
        config_path,
        data_dir,
        initialization_reference,
        adoption_reference,
    }))
}

fn parse_data_args(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|arg| is_help(arg)) {
        return Ok(Command::Help);
    }
    let Some((subcommand, rest)) = args.split_first() else {
        return Err(
            "data requires one of: status, archive, restore, prune, migrate-layout, export, import"
                .to_owned(),
        );
    };
    match subcommand.as_str() {
        "status" => {
            let mut json = false;
            let mut config_path = None;
            let mut data_dir = None;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--json" => json = true,
                    "--config" => {
                        index += 1;
                        config_path =
                            Some(parse_path(rest.get(index).map(String::as_str), "--config")?);
                    }
                    value if value.starts_with("--config=") => {
                        config_path = Some(parse_path(Some(&value[9..]), "--config")?);
                    }
                    "--data-dir" => {
                        index += 1;
                        data_dir = Some(parse_path(
                            rest.get(index).map(String::as_str),
                            "--data-dir",
                        )?);
                    }
                    value if value.starts_with("--data-dir=") => {
                        data_dir = Some(parse_path(Some(&value[11..]), "--data-dir")?);
                    }
                    other => return Err(format!("unexpected data status argument {other:?}")),
                }
                index += 1;
            }
            Ok(Command::Data(crate::local_data_ops::DataCommand::Status {
                json,
                config_path,
                data_dir,
            }))
        }
        "archive" => {
            let mut output = None;
            let mut include_checkpoints = false;
            let mut include_seal_key = false;
            let mut allow_online = false;
            let mut config_path = None;
            let mut data_dir = None;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--output" | "-o" => {
                        index += 1;
                        output = Some(parse_path(rest.get(index).map(String::as_str), "--output")?);
                    }
                    value if value.starts_with("--output=") => {
                        output = Some(parse_path(Some(&value[9..]), "--output")?);
                    }
                    "--include-checkpoints" => include_checkpoints = true,
                    "--include-seal-key" => include_seal_key = true,
                    "--online" => allow_online = true,
                    "--config" => {
                        index += 1;
                        config_path =
                            Some(parse_path(rest.get(index).map(String::as_str), "--config")?);
                    }
                    value if value.starts_with("--config=") => {
                        config_path = Some(parse_path(Some(&value[9..]), "--config")?);
                    }
                    "--data-dir" => {
                        index += 1;
                        data_dir = Some(parse_path(
                            rest.get(index).map(String::as_str),
                            "--data-dir",
                        )?);
                    }
                    value if value.starts_with("--data-dir=") => {
                        data_dir = Some(parse_path(Some(&value[11..]), "--data-dir")?);
                    }
                    other => return Err(format!("unexpected data archive argument {other:?}")),
                }
                index += 1;
            }
            let output =
                output.ok_or_else(|| "data archive requires --output <PATH>".to_owned())?;
            Ok(Command::Data(crate::local_data_ops::DataCommand::Archive {
                output,
                include_checkpoints,
                include_seal_key,
                allow_online,
                config_path,
                data_dir,
            }))
        }
        "restore" => {
            let mut input = None;
            let mut data_dir = None;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--input" | "-i" => {
                        index += 1;
                        input = Some(parse_path(rest.get(index).map(String::as_str), "--input")?);
                    }
                    value if value.starts_with("--input=") => {
                        input = Some(parse_path(Some(&value[8..]), "--input")?);
                    }
                    "--data-dir" => {
                        index += 1;
                        data_dir = Some(parse_path(
                            rest.get(index).map(String::as_str),
                            "--data-dir",
                        )?);
                    }
                    value if value.starts_with("--data-dir=") => {
                        data_dir = Some(parse_path(Some(&value[11..]), "--data-dir")?);
                    }
                    other => return Err(format!("unexpected data restore argument {other:?}")),
                }
                index += 1;
            }
            let input = input.ok_or_else(|| "data restore requires --input <PATH>".to_owned())?;
            let data_dir =
                data_dir.ok_or_else(|| "data restore requires --data-dir <PATH>".to_owned())?;
            Ok(Command::Data(crate::local_data_ops::DataCommand::Restore {
                input,
                data_dir,
            }))
        }
        "prune" => {
            let mut dry_run = false;
            let mut older_than_days = 7u64;
            let mut json = false;
            let mut config_path = None;
            let mut data_dir = None;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--dry-run" => dry_run = true,
                    "--json" => json = true,
                    "--older-than-days" => {
                        index += 1;
                        older_than_days =
                            parse_days(rest.get(index).map(String::as_str), "--older-than-days")?;
                    }
                    value if value.starts_with("--older-than-days=") => {
                        older_than_days = parse_days(Some(&value[18..]), "--older-than-days")?;
                    }
                    "--config" => {
                        index += 1;
                        config_path =
                            Some(parse_path(rest.get(index).map(String::as_str), "--config")?);
                    }
                    value if value.starts_with("--config=") => {
                        config_path = Some(parse_path(Some(&value[9..]), "--config")?);
                    }
                    "--data-dir" => {
                        index += 1;
                        data_dir = Some(parse_path(
                            rest.get(index).map(String::as_str),
                            "--data-dir",
                        )?);
                    }
                    value if value.starts_with("--data-dir=") => {
                        data_dir = Some(parse_path(Some(&value[11..]), "--data-dir")?);
                    }
                    other => return Err(format!("unexpected data prune argument {other:?}")),
                }
                index += 1;
            }
            Ok(Command::Data(crate::local_data_ops::DataCommand::Prune {
                dry_run,
                older_than_days,
                json,
                config_path,
                data_dir,
            }))
        }
        "migrate-layout" => {
            let mut config_path = None;
            let mut data_dir = None;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--config" => {
                        index += 1;
                        config_path =
                            Some(parse_path(rest.get(index).map(String::as_str), "--config")?);
                    }
                    value if value.starts_with("--config=") => {
                        config_path = Some(parse_path(Some(&value[9..]), "--config")?);
                    }
                    "--data-dir" => {
                        index += 1;
                        data_dir = Some(parse_path(
                            rest.get(index).map(String::as_str),
                            "--data-dir",
                        )?);
                    }
                    value if value.starts_with("--data-dir=") => {
                        data_dir = Some(parse_path(Some(&value[11..]), "--data-dir")?);
                    }
                    other => {
                        return Err(format!("unexpected data migrate-layout argument {other:?}"));
                    }
                }
                index += 1;
            }
            Ok(Command::Data(
                crate::local_data_ops::DataCommand::MigrateLayout {
                    config_path,
                    data_dir,
                },
            ))
        }
        "export" => {
            let mut output = None;
            let mut include_seal_key = false;
            let mut include_checkpoints = false;
            let mut allow_online = false;
            let mut json = false;
            let mut config_path = None;
            let mut data_dir = None;
            let mut database_url_file = None;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--output" | "-o" => {
                        index += 1;
                        output = Some(parse_path(rest.get(index).map(String::as_str), "--output")?);
                    }
                    value if value.starts_with("--output=") => {
                        output = Some(parse_path(Some(&value[9..]), "--output")?);
                    }
                    "--include-seal-key" => include_seal_key = true,
                    "--include-checkpoints" => include_checkpoints = true,
                    "--online" => allow_online = true,
                    "--json" => json = true,
                    "--config" => {
                        index += 1;
                        config_path =
                            Some(parse_path(rest.get(index).map(String::as_str), "--config")?);
                    }
                    value if value.starts_with("--config=") => {
                        config_path = Some(parse_path(Some(&value[9..]), "--config")?);
                    }
                    "--data-dir" => {
                        index += 1;
                        data_dir = Some(parse_path(
                            rest.get(index).map(String::as_str),
                            "--data-dir",
                        )?);
                    }
                    value if value.starts_with("--data-dir=") => {
                        data_dir = Some(parse_path(Some(&value[11..]), "--data-dir")?);
                    }
                    "--database-url-file" => {
                        index += 1;
                        database_url_file = Some(parse_path(
                            rest.get(index).map(String::as_str),
                            "--database-url-file",
                        )?);
                    }
                    value if value.starts_with("--database-url-file=") => {
                        database_url_file =
                            Some(parse_path(Some(&value[20..]), "--database-url-file")?);
                    }
                    other => return Err(format!("unexpected data export argument {other:?}")),
                }
                index += 1;
            }
            let output = output.ok_or_else(|| "data export requires --output <PATH>".to_owned())?;
            let source = match (database_url_file, config_path, data_dir) {
                (Some(url_file), None, None) => {
                    crate::local_data_ops::ExportSource::PostgresUrlFile(url_file)
                }
                (Some(_), _, _) => {
                    return Err(
                        "data export cannot combine --database-url-file with --config or --data-dir"
                            .to_owned(),
                    );
                }
                (None, config_path, data_dir) => {
                    crate::local_data_ops::ExportSource::LocalOrConfig {
                        config_path,
                        data_dir,
                    }
                }
            };
            Ok(Command::Data(crate::local_data_ops::DataCommand::Export {
                output,
                source,
                include_seal_key,
                include_checkpoints,
                allow_online,
                json,
            }))
        }
        "import" => {
            let mut input = None;
            let mut data_dir = None;
            let mut config_path = None;
            let mut database_url_file = None;
            let mut dry_run = false;
            let mut json = false;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--input" | "-i" => {
                        index += 1;
                        input = Some(parse_path(rest.get(index).map(String::as_str), "--input")?);
                    }
                    value if value.starts_with("--input=") => {
                        input = Some(parse_path(Some(&value[8..]), "--input")?);
                    }
                    "--data-dir" => {
                        index += 1;
                        data_dir = Some(parse_path(
                            rest.get(index).map(String::as_str),
                            "--data-dir",
                        )?);
                    }
                    value if value.starts_with("--data-dir=") => {
                        data_dir = Some(parse_path(Some(&value[11..]), "--data-dir")?);
                    }
                    "--config" => {
                        index += 1;
                        config_path =
                            Some(parse_path(rest.get(index).map(String::as_str), "--config")?);
                    }
                    value if value.starts_with("--config=") => {
                        config_path = Some(parse_path(Some(&value[9..]), "--config")?);
                    }
                    "--database-url-file" => {
                        index += 1;
                        database_url_file = Some(parse_path(
                            rest.get(index).map(String::as_str),
                            "--database-url-file",
                        )?);
                    }
                    value if value.starts_with("--database-url-file=") => {
                        database_url_file =
                            Some(parse_path(Some(&value[20..]), "--database-url-file")?);
                    }
                    "--dry-run" => dry_run = true,
                    "--json" => json = true,
                    other => return Err(format!("unexpected data import argument {other:?}")),
                }
                index += 1;
            }
            let input = input.ok_or_else(|| "data import requires --input <PATH>".to_owned())?;
            let target = match (data_dir, database_url_file, config_path) {
                (Some(dir), None, None) => crate::local_data_ops::ImportTarget::SqliteDir(dir),
                (None, Some(url_file), None) => {
                    crate::local_data_ops::ImportTarget::PostgresUrlFile(url_file)
                }
                (None, None, Some(cfg)) => crate::local_data_ops::ImportTarget::Config(cfg),
                (None, None, None) => {
                    return Err(
                        "data import requires exactly one target: --data-dir <PATH>, --database-url-file <PATH>, or --config <PATH>"
                            .to_owned(),
                    );
                }
                _ => {
                    return Err(
                        "data import accepts only one of --data-dir, --database-url-file, or --config"
                            .to_owned(),
                    );
                }
            };
            Ok(Command::Data(crate::local_data_ops::DataCommand::Import {
                input,
                target,
                dry_run,
                json,
            }))
        }
        other => Err(format!(
            "unknown data subcommand {other:?}; expected status, archive, restore, prune, migrate-layout, export, or import"
        )),
    }
}

fn parse_days(value: Option<&str>, flag: &str) -> Result<u64, String> {
    value
        .ok_or_else(|| format!("{flag} needs a non-negative integer"))?
        .parse::<u64>()
        .map_err(|_| format!("{flag} must be a non-negative integer"))
}

fn complete_authorization_pair(
    enabled: bool,
    reference: Option<String>,
    switch: &str,
    reference_flag: &str,
) -> Result<Option<String>, String> {
    match (enabled, reference) {
        (false, None) => Ok(None),
        (true, Some(reference)) => Ok(Some(reference)),
        (true, None) => Err(format!("{switch} requires {reference_flag} <REF>")),
        (false, Some(_)) => Err(format!("{reference_flag} requires {switch}")),
    }
}

fn parse_port(value: Option<&str>) -> Result<u16, String> {
    value
        .ok_or_else(|| "--port needs a value".to_owned())?
        .parse::<u16>()
        .map_err(|_| "--port must be an integer from 1 to 65535".to_owned())
        .and_then(|port| {
            (port != 0)
                .then_some(port)
                .ok_or_else(|| "--port must not be 0".to_owned())
        })
}

fn parse_identity_mode(
    value: Option<&str>,
) -> Result<awaken_control::ManagementIdentityMode, String> {
    value
        .and_then(awaken_control::ManagementIdentityMode::parse)
        .ok_or_else(|| "--identity-mode expects no-login, self-managed, or awaken-cloud".to_owned())
}

fn parse_sandbox_tier(
    value: Option<&str>,
) -> Result<awaken_deployment_config::SandboxTier, String> {
    let raw = value
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            "--sandbox needs a mode: namespace, docker, podman, k8s, local, none, off, or disabled"
                .to_owned()
        })?;
    raw.trim()
        .to_ascii_lowercase()
        .parse::<awaken_deployment_config::SandboxTier>()
        .map_err(|_| {
            format!(
                "invalid --sandbox={raw:?}; expected namespace, docker, podman, k8s, local, none, off, or disabled"
            )
        })
}

fn apply_explicit_sandbox(
    slot: &mut Option<awaken_deployment_config::SandboxTier>,
    tier: awaken_deployment_config::SandboxTier,
) -> Result<(), String> {
    if let Some(previous) = *slot
        && previous != tier
    {
        return Err(format!(
            "conflicting --sandbox options: {} and {}",
            previous.as_str(),
            tier.as_str()
        ));
    }
    *slot = Some(tier);
    Ok(())
}

fn resolve_cli_sandbox_flags(
    explicit: Option<awaken_deployment_config::SandboxTier>,
    no_sandbox: bool,
) -> Result<Option<awaken_deployment_config::SandboxTier>, String> {
    match (explicit, no_sandbox) {
        (Some(tier), true) if tier != awaken_deployment_config::SandboxTier::Local => Err(format!(
            "--no-sandbox conflicts with --sandbox {}",
            tier.as_str()
        )),
        (_, true) => Ok(Some(awaken_deployment_config::SandboxTier::Local)),
        (Some(tier), false) => Ok(Some(tier)),
        (None, false) => Ok(None),
    }
}

fn parse_cloud_models(value: Option<&str>) -> Result<crate::config::CloudModelMode, String> {
    crate::config::CloudModelMode::parse(
        value.ok_or_else(|| "--cloud-models needs disabled or enabled".to_owned())?,
    )
}

fn parse_path(value: Option<&str>, flag: &str) -> Result<std::path::PathBuf, String> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(std::path::PathBuf::from)
        .ok_or_else(|| format!("{flag} needs a non-empty path"))
}

fn parse_exact_value(value: Option<&str>, flag: &str) -> Result<String, String> {
    value
        .filter(|value| !value.is_empty() && value.trim() == *value)
        .map(str::to_owned)
        .ok_or_else(|| format!("{flag} needs a non-empty value without surrounding whitespace"))
}

fn is_help(value: &str) -> bool {
    value == "-h" || value == "--help"
}

pub fn print_help() {
    println!(
        "Awaken\n\nUSAGE:\n    awaken [COMMAND] [OPTIONS]\n\nRunning `awaken` without a command is the same as `awaken all-in-one`.\nLocal startup defaults to embedded IAM and BYOK; Cloud access is explicitly selected.\n\nCOMMANDS:\n    console                         Reopen and authorize the running local console (no restart)\n    all-in-one                      Run Control, Coordinator, and the local Worker together\n    control                         Run only the authoring and publication service\n    coordinator                     Run only Session, Run, Dispatch, and Worker coordination\n    control iam profile             Print the compiled Workspace IAM profile\n    control iam profile runtime     Print the compiled Hosted Runtime IAM profile\n    control surface profile runtime Print the hosted Control-to-Coordinator route profile\n    database migrate                Verify installation identity, apply deployment schema migrations, and exit\n                                    (a Local all-in-one with an empty data directory initializes itself)\n    data status [--json]            Inspect local data layout, SQLite state, checkpoints, and disk usage\n    data archive --output PATH [--online]\n                                    Physical local SQLite backup (VACUUM INTO .db pages; requires stopped instance unless --online)\n    data restore --input PATH --data-dir PATH\n                                    Restore a physical SQLite archive into a verified empty target directory\n    data prune [--dry-run] [--older-than-days N]\n                                    Reclaim expired local checkpoints and orphaned runtime scratch directories (requires stopped instance)\n    data migrate-layout             Convert a stopped Layout v1 flat data directory into Layout v2 4-layer / 6-DB layout\n    data export --output PATH [--data-dir PATH | --config PATH | --database-url-file PATH] [--online]\n                                    Portable streaming cross-backend logical snapshot (SQLite or PostgreSQL + ObjectFileStore + Skills)\n    data import --input PATH (--data-dir PATH | --database-url-file PATH | --config PATH) [--dry-run]\n                                    Import a portable snapshot into an empty Layout v2 SQLite dir or pre-migrated PostgreSQL (+ ObjectFileStore)\n    doctor [--json]                 Check configuration, storage, and listener readiness\n    doctor acp [--json] [--probe] [--config PATH]\n                                    Discover local agents; optionally negotiate an installed adapter\n    config [--json]                 Print effective, redacted configuration\n    version                         Print the installed version\n\nOPTIONS:\n    --config PATH                  Read typed configuration from PATH\n    --port PORT                    Override the listen port\n    --data-dir PATH                Override the persistent data root (default ~/.awaken; also database migrate / data)\n    --sandbox MODE                 Select sandbox backend: namespace, docker, podman, k8s, local, none, off, or disabled\n    --no-sandbox                   Explicitly disable OS/container sandbox isolation (alias for --sandbox none)\n    --workdir PATH                 Execute local sessions directly in host directory PATH (namespace or --no-sandbox only)\n    --container-image IMAGE        OCI image reference (e.g. ghcr.io/.../awaken-sandbox@sha256:...) for docker/podman/k8s tiers\n    --no-browser                   Do not open the browser; console prints a one-time handoff\n    --path PATH                    Console-only target page (default /)\n    --token-file PATH              Console-only current Org administrator credential file\n    --identity-mode MODE           no-login, self-managed, or awaken-cloud\n    --cloud-models MODE            disabled or enabled (requires awaken-cloud identity)\n    --initialize-installation      Database-migrate-only first-install switch\n    --initialization-reference REF Required operator reference authorizing initialization\n    --adopt-unbound-existing       Database-migrate-only legacy adoption switch\n    --adoption-reference REF       Required operator reference authorizing legacy adoption\n    -h, --help                     Print this help\n\nThe execution service is the separate `awaken-worker` binary."
    );
}

/// Parse one role-specific executable. It serves by default and exposes only
/// that role's migration command; no role-selection command is accepted.
pub fn parse_service_binary_command(
    args: impl IntoIterator<Item = String>,
) -> Result<ServiceBinaryCommand, String> {
    let args = args.into_iter().collect::<Vec<_>>();
    if args.iter().any(|argument| is_help(argument)) {
        return Ok(ServiceBinaryCommand::Help);
    }
    if args.first().is_some_and(|argument| argument == "database") {
        return parse_database_args(&args[1..]).map(|command| match command {
            Command::DatabaseMigrate(args) => ServiceBinaryCommand::DatabaseMigrate(args),
            _ => unreachable!("database parser returns only migration"),
        });
    }
    parse_service_args(&args).map(ServiceBinaryCommand::Serve)
}

pub fn print_service_help(binary: &str) {
    println!(
        "{binary}\n\nUSAGE:\n    {binary} [OPTIONS]\n    {binary} database migrate [--config PATH] [--data-dir PATH] [INSTALLATION AUTHORIZATION]\n\nOPTIONS:\n    --config PATH                  Read typed configuration from PATH\n    --initialize-installation      Explicitly initialize local storage or a verified empty PostgreSQL target\n    --initialization-reference REF Required operator change/ticket reference for initialization\n    --adopt-unbound-existing       Explicitly adopt a verified legacy PostgreSQL target\n    --adoption-reference REF       Required operator change/ticket reference for legacy adoption\n    --port PORT                    Override the listen port\n    --data-dir PATH                Override the persistent data root\n    --identity-mode MODE           no-login, self-managed, or awaken-cloud\n    --cloud-models MODE            disabled or enabled\n    -h, --help                     Print this help"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_recovery_reuses_service_options_without_starting_a_service() {
        // DT-CONSOLE parser: R1 omitted target -> /; R2 config/data/port plus
        // target/operator file -> one Console command. R3 missing or duplicate
        // recovery values/unknown flags -> refuse, never start AllInOne.
        let Command::Console(default) = parse_args(["console".into()]).unwrap() else {
            panic!("console command");
        };
        assert_eq!(default.path, "/");
        let args = [
            "console",
            "--port",
            "8081",
            "--data-dir",
            "/local",
            "--path=/w/default/overview?tab=active",
            "--token-file",
            "/operator",
            "--no-browser",
        ];
        let Command::Console(parsed) = parse_args(args.map(str::to_owned)).unwrap() else {
            panic!("console command");
        };
        assert_eq!(parsed.service.port, Some(8081));
        assert_eq!(parsed.service.data_dir, Some("/local".into()));
        assert!(parsed.service.no_browser);
        assert_eq!(parsed.token_file, Some("/operator".into()));
        assert_eq!(parsed.path, "/w/default/overview?tab=active");
        for args in [
            vec!["console", "--path"],
            vec!["console", "--path=/", "--path=/other"],
            vec!["console", "--unknown"],
        ] {
            assert!(parse_args(args.into_iter().map(str::to_owned)).is_err());
        }
    }

    #[test]
    fn command_line_modes_are_explicit() {
        // Cause/effect decision table:
        // R1 no command -> the canonical all-in-one role; R2 each service name ->
        // exactly that service role; R3 Control IAM suffix -> the matching report;
        // R4 retired overlapping names -> reject instead of preserving a second
        // command path; R5 service options -> stay attached to the selected role,
        // including the implicit all-in-one role. Initialization flags still
        // require the explicit database command and cannot authorize startup;
        // R6 bare/configured doctor -> deployment checks; R7 doctor acp -> the
        // existing runtime-specific diagnostic owner; invalid mixtures -> reject.
        assert_eq!(
            parse_args(Vec::new()).unwrap(),
            Command::AllInOne(ServiceArgs::default())
        );
        assert_eq!(
            parse_args(["all-in-one".into()]).unwrap(),
            Command::AllInOne(ServiceArgs::default())
        );
        assert_eq!(
            parse_args(["control".into()]).unwrap(),
            Command::Control(ServiceArgs::default())
        );
        assert_eq!(
            parse_args(["coordinator".into()]).unwrap(),
            Command::Coordinator(ServiceArgs::default())
        );
        assert_eq!(
            parse_args(["control".into(), "iam".into(), "profile".into()]).unwrap(),
            Command::ControlIamProfile
        );
        assert!(
            parse_args([
                "control".into(),
                "iam".into(),
                "profile".into(),
                "resources".into()
            ])
            .is_err(),
            "the retired parallel resource profile has no compatibility command"
        );
        assert_eq!(
            parse_args([
                "control".into(),
                "iam".into(),
                "profile".into(),
                "runtime".into()
            ])
            .unwrap(),
            Command::ControlIamRuntimeProfile
        );
        assert_eq!(
            parse_args([
                "control".into(),
                "surface".into(),
                "profile".into(),
                "runtime".into()
            ])
            .unwrap(),
            Command::ControlHostedRuntimeRouteProfile
        );
        assert!(
            parse_args([
                "control".into(),
                "iam".into(),
                "profile".into(),
                "extra".into()
            ])
            .is_err()
        );
        assert_eq!(
            parse_args(["database".into(), "migrate".into()]).unwrap(),
            Command::DatabaseMigrate(DatabaseMigrateArgs::default())
        );
        assert_eq!(
            parse_args([
                "database".into(),
                "migrate".into(),
                "--config".into(),
                "/etc/awaken/config.toml".into(),
            ])
            .unwrap(),
            Command::DatabaseMigrate(DatabaseMigrateArgs {
                config_path: Some("/etc/awaken/config.toml".into()),
                ..Default::default()
            })
        );
        // A migration addresses the same data root `awaken --data-dir` serves.
        for data_dir in [
            vec!["--data-dir".to_owned(), "/srv/awaken".to_owned()],
            vec!["--data-dir=/srv/awaken".to_owned()],
        ] {
            assert_eq!(
                parse_args(
                    ["database".to_owned(), "migrate".to_owned()]
                        .into_iter()
                        .chain(data_dir)
                )
                .unwrap(),
                Command::DatabaseMigrate(DatabaseMigrateArgs {
                    data_dir: Some("/srv/awaken".into()),
                    ..Default::default()
                })
            );
        }
        assert!(parse_args(["database".into(), "migrate".into(), "--data-dir".into()]).is_err());
        assert_eq!(parse_args(["--help".into()]).unwrap(), Command::Help);
        assert_eq!(
            parse_args(["all-in-one".into(), "--port".into(), "9123".into()]).unwrap(),
            Command::AllInOne(ServiceArgs {
                port: Some(9123),
                ..Default::default()
            })
        );
        assert_eq!(
            parse_args(["--port".into(), "9123".into()]).unwrap(),
            parse_args(["all-in-one".into(), "--port".into(), "9123".into()]).unwrap()
        );
        assert!(parse_args(["--initialize-installation".into()]).is_err());
        assert!(parse_args(["--unknown-option".into()]).is_err());
        assert_eq!(
            parse_args(["--port".into(), "9123".into(), "--help".into()]).unwrap(),
            Command::Help
        );
        assert_eq!(
            parse_args([
                "control".into(),
                "--identity-mode=awaken-cloud".into(),
                "--cloud-models".into(),
                "enabled".into(),
            ])
            .unwrap(),
            Command::Control(ServiceArgs {
                identity_mode: Some(awaken_control::ManagementIdentityMode::AwakenCloud),
                cloud_models: Some(crate::config::CloudModelMode::Enabled),
                ..Default::default()
            })
        );
        for retired in ["start", "serve", "management", "worker"] {
            assert!(parse_args([retired.to_owned()]).is_err(), "R4 {retired}");
        }
        assert_eq!(
            parse_args(["doctor".into(), "acp".into(), "--json".into()]).unwrap(),
            Command::DoctorAcp {
                json: true,
                probe: false,
                config_path: None
            }
        );
        assert_eq!(
            parse_args(["doctor".into()]).unwrap(),
            Command::Doctor {
                json: false,
                config_path: None,
                sandbox: None,
                workdir: None,
                container_image: None,
            }
        );
        assert_eq!(
            parse_args([
                "doctor".into(),
                "--json".into(),
                "--config=/etc/awaken/config.toml".into(),
            ])
            .unwrap(),
            Command::Doctor {
                json: true,
                config_path: Some("/etc/awaken/config.toml".into()),
                sandbox: None,
                workdir: None,
                container_image: None,
            }
        );
        assert!(parse_args(["doctor".into(), "providers".into()]).is_err());
    }

    #[test]
    fn acp_diagnostic_options_preserve_config_and_reject_invalid_flags() {
        assert_eq!(
            parse_args(
                [
                    "doctor",
                    "acp",
                    "--probe",
                    "--json",
                    "--config",
                    "local.toml"
                ]
                .map(String::from)
            )
            .unwrap(),
            Command::DoctorAcp {
                json: true,
                probe: true,
                config_path: Some("local.toml".into()),
            }
        );
        assert!(parse_args(["doctor", "acp", "--probe", "--install"].map(String::from)).is_err());
        assert!(parse_args(["doctor", "acp", "--config"].map(String::from)).is_err());
    }

    #[test]
    fn role_binary_accepts_options_but_cannot_switch_role() {
        // Cause/effect decision table: B1 ordinary service options -> one parsed
        // option set; B2 help -> no service start; B3 a role/command token ->
        // reject. The executable supplies the role separately, so no argument
        // can make awaken-control acquire Coordinator authority or vice versa.
        assert_eq!(
            parse_service_binary_command([
                "--config".into(),
                "/etc/awaken/control.toml".into(),
                "--port=3000".into(),
            ])
            .unwrap(),
            ServiceBinaryCommand::Serve(ServiceArgs {
                config_path: Some("/etc/awaken/control.toml".into()),
                port: Some(3000),
                ..Default::default()
            }),
            "B1"
        );
        assert_eq!(
            parse_service_binary_command(["--help".into()]).unwrap(),
            ServiceBinaryCommand::Help,
            "B2"
        );
        assert!(
            parse_service_binary_command(["coordinator".into()]).is_err(),
            "B3"
        );
        assert_eq!(
            parse_service_binary_command([
                "database".into(),
                "migrate".into(),
                "--config=/etc/awaken/control.toml".into(),
            ])
            .unwrap(),
            ServiceBinaryCommand::DatabaseMigrate(DatabaseMigrateArgs {
                config_path: Some("/etc/awaken/control.toml".into()),
                ..Default::default()
            }),
            "B4 migration remains inside the executable's fixed role"
        );
    }

    #[test]
    fn database_installation_authority_requires_complete_explicit_pairs() {
        /* Cause/effect graph: C1 initialization pair absent/complete/partial;
         * C2 adoption pair absent/complete/partial; C3 either value is blank or
         * duplicated. Effects: E1 ordinary migrate carries no bind authority;
         * E2 each complete pair carries its exact audit reference and both may
         * coexist for mixed physical targets; E3 every partial, ambiguous, or
         * blank request rejects before config/database access. Decision table:
         * A1 !C1+!C2=>E1; A2 complete C1+complete C2=>E2; A3 partial C1=>E3;
         * A4 partial C2=>E3; A5 blank/duplicate=>E3. */
        assert_eq!(
            parse_args(["database".into(), "migrate".into()]).unwrap(),
            Command::DatabaseMigrate(DatabaseMigrateArgs::default()),
            "A1"
        );
        assert_eq!(
            parse_args([
                "database".into(),
                "migrate".into(),
                "--initialize-installation".into(),
                "--initialization-reference=install-2048".into(),
                "--adopt-unbound-existing".into(),
                "--adoption-reference=change-2048".into(),
            ])
            .unwrap(),
            Command::DatabaseMigrate(DatabaseMigrateArgs {
                initialization_reference: Some("install-2048".into()),
                adoption_reference: Some("change-2048".into()),
                ..Default::default()
            }),
            "A2"
        );
        for (rule, args) in [
            (
                "A3",
                vec![
                    "database".into(),
                    "migrate".into(),
                    "--initialize-installation".into(),
                ],
            ),
            (
                "A4",
                vec![
                    "database".into(),
                    "migrate".into(),
                    "--initialization-reference=install-2048".into(),
                ],
            ),
            (
                "A5",
                vec![
                    "database".into(),
                    "migrate".into(),
                    "--adopt-unbound-existing".into(),
                    "--adoption-reference= ".into(),
                ],
            ),
            (
                "A4 adoption",
                vec![
                    "database".into(),
                    "migrate".into(),
                    "--adoption-reference=change-2048".into(),
                ],
            ),
        ] {
            assert!(parse_args(args).is_err(), "{rule}");
        }
    }

    #[test]
    fn data_subcommands_parse_and_reject_missing_required_flags() {
        use crate::local_data_ops::DataCommand;

        assert_eq!(
            parse_args(["data", "status", "--json", "--data-dir=/tmp/a"].map(String::from))
                .unwrap(),
            Command::Data(DataCommand::Status {
                json: true,
                config_path: None,
                data_dir: Some("/tmp/a".into()),
            })
        );
        assert_eq!(
            parse_args(
                [
                    "data",
                    "archive",
                    "--output",
                    "/tmp/out.zip",
                    "--include-checkpoints",
                    "--include-seal-key",
                    "--data-dir",
                    "/tmp/a",
                ]
                .map(String::from)
            )
            .unwrap(),
            Command::Data(DataCommand::Archive {
                output: "/tmp/out.zip".into(),
                include_checkpoints: true,
                include_seal_key: true,
                allow_online: false,
                config_path: None,
                data_dir: Some("/tmp/a".into()),
            })
        );
        assert_eq!(
            parse_args(
                [
                    "data",
                    "restore",
                    "--input=/tmp/out.zip",
                    "--data-dir=/tmp/restored",
                ]
                .map(String::from)
            )
            .unwrap(),
            Command::Data(DataCommand::Restore {
                input: "/tmp/out.zip".into(),
                data_dir: "/tmp/restored".into(),
            })
        );
        assert_eq!(
            parse_args(
                [
                    "data",
                    "prune",
                    "--dry-run",
                    "--older-than-days=14",
                    "--json",
                ]
                .map(String::from)
            )
            .unwrap(),
            Command::Data(DataCommand::Prune {
                dry_run: true,
                older_than_days: 14,
                json: true,
                config_path: None,
                data_dir: None,
            })
        );
        assert_eq!(
            parse_args(["data", "migrate-layout", "--data-dir", "/tmp/a"].map(String::from))
                .unwrap(),
            Command::Data(DataCommand::MigrateLayout {
                config_path: None,
                data_dir: Some("/tmp/a".into()),
            })
        );
        assert_eq!(
            parse_args(
                [
                    "data",
                    "export",
                    "--output=/tmp/export.zip",
                    "--include-seal-key",
                    "--include-checkpoints",
                    "--online",
                    "--json",
                    "--data-dir",
                    "/tmp/a",
                ]
                .map(String::from)
            )
            .unwrap(),
            Command::Data(DataCommand::Export {
                output: "/tmp/export.zip".into(),
                source: crate::local_data_ops::ExportSource::LocalOrConfig {
                    config_path: None,
                    data_dir: Some("/tmp/a".into()),
                },
                include_seal_key: true,
                include_checkpoints: true,
                allow_online: true,
                json: true,
            })
        );
        assert_eq!(
            parse_args(
                [
                    "data",
                    "archive",
                    "--output=/tmp/live.zip",
                    "--online",
                    "--data-dir=/tmp/a",
                ]
                .map(String::from)
            )
            .unwrap(),
            Command::Data(DataCommand::Archive {
                output: "/tmp/live.zip".into(),
                include_checkpoints: false,
                include_seal_key: false,
                allow_online: true,
                config_path: None,
                data_dir: Some("/tmp/a".into()),
            })
        );
        assert_eq!(
            parse_args(
                [
                    "data",
                    "export",
                    "--output=/tmp/pg-export.zip",
                    "--database-url-file=/etc/awaken/pg.url",
                ]
                .map(String::from)
            )
            .unwrap(),
            Command::Data(DataCommand::Export {
                output: "/tmp/pg-export.zip".into(),
                source: crate::local_data_ops::ExportSource::PostgresUrlFile(
                    "/etc/awaken/pg.url".into()
                ),
                include_seal_key: false,
                include_checkpoints: false,
                allow_online: false,
                json: false,
            })
        );
        assert_eq!(
            parse_args(
                [
                    "data",
                    "import",
                    "--input",
                    "/tmp/export.zip",
                    "--database-url-file=/etc/awaken/pg.url",
                    "--dry-run",
                    "--json",
                ]
                .map(String::from)
            )
            .unwrap(),
            Command::Data(DataCommand::Import {
                input: "/tmp/export.zip".into(),
                target: crate::local_data_ops::ImportTarget::PostgresUrlFile(
                    "/etc/awaken/pg.url".into()
                ),
                dry_run: true,
                json: true,
            })
        );
        assert_eq!(
            parse_args(
                [
                    "data",
                    "import",
                    "--input=/tmp/export.zip",
                    "--config=/etc/awaken/server.toml",
                ]
                .map(String::from)
            )
            .unwrap(),
            Command::Data(DataCommand::Import {
                input: "/tmp/export.zip".into(),
                target: crate::local_data_ops::ImportTarget::Config(
                    "/etc/awaken/server.toml".into()
                ),
                dry_run: false,
                json: false,
            })
        );
        for invalid in [
            vec!["data"],
            vec!["data", "unknown"],
            vec!["data", "archive"],
            vec!["data", "restore", "--input", "/tmp/a.zip"],
            vec!["data", "restore", "--data-dir", "/tmp/a"],
            vec!["data", "prune", "--older-than-days=abc"],
            vec!["data", "export"],
            vec!["data", "import", "--input", "/tmp/a.zip"],
            vec![
                "data",
                "import",
                "--input",
                "/tmp/a.zip",
                "--data-dir",
                "/tmp/d",
                "--database-url-file",
                "/tmp/pg.url",
            ],
        ] {
            assert!(
                parse_args(invalid.into_iter().map(String::from)).is_err(),
                "invalid data invocation must be rejected"
            );
        }
    }

    #[test]
    fn sandbox_workdir_and_container_image_flags_parse_and_refuse_conflicts() {
        use awaken_deployment_config::SandboxTier;

        for (raw, expected) in [
            ("namespace", SandboxTier::Namespace),
            ("docker", SandboxTier::Docker),
            ("podman", SandboxTier::Podman),
            ("k8s", SandboxTier::K8s),
            ("kubernetes", SandboxTier::K8s),
            ("local", SandboxTier::Local),
            ("none", SandboxTier::Local),
            ("off", SandboxTier::Local),
            ("disabled", SandboxTier::Local),
        ] {
            let Command::AllInOne(args) =
                parse_args(["all-in-one", "--sandbox", raw].map(String::from)).unwrap()
            else {
                panic!("expected AllInOne");
            };
            assert_eq!(args.sandbox, Some(expected), "--sandbox {raw}");
        }

        let Command::AllInOne(no_sb) = parse_args(
            ["all-in-one", "--no-sandbox", "--workdir", "/tmp/project"].map(String::from),
        )
        .unwrap() else {
            panic!("expected AllInOne");
        };
        assert_eq!(no_sb.sandbox, Some(SandboxTier::Local));
        assert_eq!(
            no_sb.workdir,
            Some(std::path::PathBuf::from("/tmp/project"))
        );

        let Command::Config {
            json,
            sandbox,
            workdir,
            container_image,
            ..
        } = parse_args(
            [
                "config",
                "--json",
                "--sandbox=docker",
                "--container-image=ghcr.io/awakenworks/awaken-sandbox:latest",
            ]
            .map(String::from),
        )
        .unwrap()
        else {
            panic!("expected Config");
        };
        assert!(json);
        assert_eq!(sandbox, Some(SandboxTier::Docker));
        assert_eq!(workdir, None);
        assert_eq!(
            container_image.as_deref(),
            Some("ghcr.io/awakenworks/awaken-sandbox:latest")
        );

        let Command::Doctor {
            json,
            sandbox,
            container_image,
            ..
        } = parse_args(
            [
                "doctor",
                "--json",
                "--sandbox",
                "k8s",
                "--container-image",
                "ghcr.io/awakenworks/awaken-sandbox@sha256:0123456789abcdef",
            ]
            .map(String::from),
        )
        .unwrap()
        else {
            panic!("expected Doctor");
        };
        assert!(json);
        assert_eq!(sandbox, Some(SandboxTier::K8s));
        assert_eq!(
            container_image.as_deref(),
            Some("ghcr.io/awakenworks/awaken-sandbox@sha256:0123456789abcdef")
        );

        for conflict in [
            vec!["all-in-one", "--no-sandbox", "--sandbox", "docker"],
            vec!["all-in-one", "--no-sandbox", "--sandbox=podman"],
            vec!["all-in-one", "--no-sandbox", "--sandbox=k8s"],
            vec!["all-in-one", "--no-sandbox", "--sandbox=namespace"],
            vec!["all-in-one", "--sandbox", "docker", "--sandbox", "podman"],
            vec!["config", "--no-sandbox", "--sandbox", "docker"],
            vec!["doctor", "--no-sandbox", "--sandbox", "namespace"],
            vec!["all-in-one", "--sandbox", "unknown-tier"],
            vec!["all-in-one", "--workdir", "/a", "--workdir", "/b"],
            vec![
                "all-in-one",
                "--container-image",
                "a",
                "--container-image",
                "b",
            ],
        ] {
            assert!(
                parse_args(conflict.iter().copied().map(String::from)).is_err(),
                "expected conflict/invalid refusal for {conflict:?}"
            );
        }
    }
}
