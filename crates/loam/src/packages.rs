//! Platform package-provider resolution for optional desktop apps.
//!
//! This is the host-side backend only. Catalog identity, recipes, signatures,
//! review and store presentation are not decided here. The module probes the
//! package managers that already exist on the host, returns a typed plan, and
//! executes only user-space installs after explicit consent. Privileged system
//! managers are handed a plan; this module never invokes sudo or elevates.

use std::collections::BTreeMap;
use std::fs;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Provider {
    Homebrew,
    Apt,
    Pacman,
    Flatpak,
}

impl Provider {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "brew" | "homebrew" => Ok(Self::Homebrew),
            "apt" | "debian" | "ubuntu" => Ok(Self::Apt),
            "pacman" | "arch" | "omarchy" => Ok(Self::Pacman),
            "flatpak" => Ok(Self::Flatpak),
            other => bail!("unknown package provider {other:?}"),
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Homebrew => "brew",
            Self::Apt => "apt",
            Self::Pacman => "pacman",
            Self::Flatpak => "flatpak",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Formula,
    Cask,
    Package,
    Aur,
    Flatpak,
}

impl Kind {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "formula" => Ok(Self::Formula),
            "cask" => Ok(Self::Cask),
            "package" => Ok(Self::Package),
            "aur" => Ok(Self::Aur),
            "flatpak" => Ok(Self::Flatpak),
            other => bail!("unknown package kind {other:?}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    Adopt,
    Install,
    Update,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Ownership {
    /// This adapter or its recipe owns the install lifecycle.
    Adapter,
    /// The package manager owns the package; uninstall/update stay with it.
    External,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Rollback {
    PreviousGeneration,
    ManagerManaged,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Privilege {
    User,
    SystemElevation,
}

#[derive(Clone, Debug, Serialize)]
pub struct Detection {
    pub provider: Provider,
    pub available: bool,
    pub version: Option<String>,
    pub omarchy: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Plan {
    pub provider: Provider,
    pub id: String,
    pub kind: Kind,
    pub installed: bool,
    pub installed_version: Option<String>,
    pub candidate_version: Option<String>,
    pub action: Action,
    pub ownership: Ownership,
    pub rollback: Rollback,
    pub privilege: Privilege,
    pub command: Vec<String>,
    pub simulation: Option<String>,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Query<'a> {
    pub provider: Provider,
    pub id: &'a str,
    pub kind: Kind,
    pub aur_reviewed: bool,
    pub remote: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandResult {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

pub trait Runner {
    fn run(&self, program: &str, args: &[&str]) -> Result<CommandResult>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<CommandResult> {
        let output = Command::new(program)
            .args(args)
            .output()
            .with_context(|| format!("run {program}"))?;
        Ok(CommandResult {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

fn command_output(runner: &impl Runner, program: &str, args: &[&str]) -> Option<String> {
    runner
        .run(program, args)
        .ok()
        .filter(|result| result.success)
        .map(|result| result.stdout)
}

fn os_release() -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    if let Ok(text) = fs::read_to_string("/etc/os-release") {
        for line in text.lines() {
            if let Some((key, value)) = line.split_once('=') {
                values.insert(key.to_owned(), value.trim_matches('"').to_owned());
            }
        }
    }
    values
}

fn is_omarchy() -> bool {
    let release = os_release();
    release.get("ID").is_some_and(|id| id == "omarchy")
        || release
            .get("ID_LIKE")
            .is_some_and(|like| like.split_whitespace().any(|id| id == "omarchy"))
        || command_exists("omarchy-pkg-install")
}

fn command_exists(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|directory| {
        let candidate = directory.join(program);
        is_executable(&candidate)
    })
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &std::path::Path) -> bool {
    path.is_file()
}

#[must_use]
pub fn detect_with(runner: &impl Runner) -> Vec<Detection> {
    let omarchy = is_omarchy();
    [
        (Provider::Homebrew, "brew", &["--version"][..]),
        (Provider::Apt, "apt-get", &["--version"][..]),
        (Provider::Pacman, "pacman", &["--version"][..]),
        (Provider::Flatpak, "flatpak", &["--version"][..]),
    ]
    .into_iter()
    .map(|(provider, program, args)| {
        let result = runner.run(program, args);
        match result {
            Ok(result) if result.success => Detection {
                provider,
                available: true,
                version: result
                    .stdout
                    .lines()
                    .next()
                    .map(str::trim)
                    .map(str::to_owned),
                omarchy: provider == Provider::Pacman && omarchy,
                reason: None,
            },
            Ok(result) => Detection {
                provider,
                available: false,
                version: None,
                omarchy: provider == Provider::Pacman && omarchy,
                reason: Some(result.stderr.trim().to_owned()),
            },
            Err(error) => Detection {
                provider,
                available: false,
                version: None,
                omarchy: provider == Provider::Pacman && omarchy,
                reason: Some(error.to_string()),
            },
        }
    })
    .collect()
}

fn parse_apt_policy(stdout: &str) -> (bool, Option<String>, Option<String>) {
    let mut installed = None;
    let mut candidate = None;
    for line in stdout.lines() {
        if let Some(value) = line.strip_prefix("  Installed:") {
            let value = value.trim();
            installed = (value != "(none)").then(|| value.to_owned());
        } else if let Some(value) = line.strip_prefix("  Candidate:") {
            let value = value.trim();
            candidate = (value != "(none)").then(|| value.to_owned());
        }
    }
    (installed.is_some(), installed, candidate)
}

fn brew_installed(runner: &impl Runner, id: &str) -> Option<String> {
    let output = command_output(runner, "brew", &["list", "--versions", id])?;
    output.split_whitespace().nth(1).map(str::to_owned)
}

fn brew_candidate(runner: &impl Runner, id: &str, kind: Kind) -> Option<String> {
    let args = match kind {
        Kind::Cask => vec!["info", "--json=v2", "--cask", id],
        _ => vec!["info", "--json=v2", "--formula", id],
    };
    let output = command_output(runner, "brew", &args)?;
    let value: serde_json::Value = serde_json::from_str(&output).ok()?;
    match kind {
        Kind::Cask => value["casks"][0]["version"].as_str().map(str::to_owned),
        _ => value["formulae"][0]["versions"]["stable"]
            .as_str()
            .map(str::to_owned),
    }
}

fn pacman_version(runner: &impl Runner, id: &str) -> Option<String> {
    command_output(runner, "pacman", &["-Q", id])
        .and_then(|output| output.split_whitespace().nth(1).map(str::to_owned))
}

fn pacman_candidate(runner: &impl Runner, id: &str) -> Option<String> {
    command_output(runner, "pacman", &["-Si", id]).and_then(|output| {
        output.lines().find_map(|line| {
            line.strip_prefix("Version")
                .and_then(|rest| rest.split_once(':'))
                .map(|(_, value)| value.trim().to_owned())
        })
    })
}

fn flatpak_installed(runner: &impl Runner, id: &str) -> Option<String> {
    let output = command_output(
        runner,
        "flatpak",
        &["list", "--app", "--columns=application,version"],
    )?;
    output.lines().find_map(|line| {
        let mut parts = line.split('\t');
        (parts.next() == Some(id)).then(|| parts.next().unwrap_or("installed").to_owned())
    })
}

fn flatpak_candidate(runner: &impl Runner, remote: &str, id: &str) -> Option<String> {
    let output = command_output(runner, "flatpak", &["remote-info", "--user", remote, id])?;
    output.lines().find_map(|line| {
        line.trim()
            .strip_prefix("Version:")
            .map(|value| value.trim().to_owned())
    })
}

pub fn plan_with(runner: &impl Runner, query: &Query<'_>) -> Result<Plan> {
    if query.id.is_empty() || query.id.starts_with('-') {
        bail!("package id must be a non-empty, non-option value");
    }
    let (
        installed,
        installed_version,
        candidate_version,
        action,
        privilege,
        command,
        simulation,
        notes,
    ) = match query.provider {
        Provider::Homebrew => {
            let installed_version = brew_installed(runner, query.id);
            let candidate_version = brew_candidate(runner, query.id, query.kind);
            let mut command = vec!["brew".to_owned(), "install".to_owned()];
            if query.kind == Kind::Cask {
                command.push("--cask".to_owned());
            }
            command.push(query.id.to_owned());
            (
                installed_version.is_some(),
                installed_version.clone(),
                candidate_version.clone(),
                if installed_version.is_some() {
                    Action::Adopt
                } else if candidate_version.is_some() {
                    Action::Install
                } else {
                    Action::Unavailable
                },
                Privilege::User,
                command,
                None,
                Vec::new(),
            )
        }
        Provider::Apt => {
            let policy =
                command_output(runner, "apt-cache", &["policy", query.id]).unwrap_or_default();
            let (installed, installed_version, candidate_version) = parse_apt_policy(&policy);
            let simulation = command_output(
                runner,
                "apt-get",
                &["--simulate", "--quiet", "install", query.id],
            );
            let mut notes = vec!["APT install/upgrade/uninstall stays with the system package manager; arbitrary rollback is not claimed.".to_owned()];
            if simulation.is_none() {
                notes.push("APT simulation produced no readable result.".to_owned());
            }
            (
                installed,
                installed_version,
                candidate_version.clone(),
                if installed {
                    Action::Adopt
                } else if candidate_version.is_some() {
                    Action::Install
                } else {
                    Action::Unavailable
                },
                Privilege::SystemElevation,
                vec![
                    "apt-get".to_owned(),
                    "install".to_owned(),
                    "--no-install-recommends".to_owned(),
                    query.id.to_owned(),
                ],
                simulation,
                notes,
            )
        }
        Provider::Pacman => {
            if query.kind == Kind::Aur && !query.aur_reviewed {
                bail!("AUR packages require explicit reviewed opt-in (--aur-reviewed)");
            }
            let installed_version = pacman_version(runner, query.id);
            let candidate_version = pacman_candidate(runner, query.id);
            let omarchy = is_omarchy();
            let install_program = if omarchy && command_exists("omarchy-pkg-install") {
                "omarchy-pkg-install"
            } else {
                "pacman"
            };
            let command = if install_program == "pacman" {
                vec![
                    "pacman".to_owned(),
                    "-S".to_owned(),
                    "--needed".to_owned(),
                    query.id.to_owned(),
                ]
            } else {
                vec![install_program.to_owned(), query.id.to_owned()]
            };
            let notes = vec![
                "Official repositories are preferred; AUR is only planned with explicit review."
                    .to_owned(),
                if omarchy {
                    "Omarchy detected: prefer its managed package command and update lifecycle."
                        .to_owned()
                } else {
                    "System package manager owns update/uninstall lifecycle.".to_owned()
                },
            ];
            (
                installed_version.is_some(),
                installed_version.clone(),
                candidate_version.clone(),
                if installed_version.is_some() {
                    Action::Adopt
                } else if candidate_version.is_some() {
                    Action::Install
                } else {
                    Action::Unavailable
                },
                Privilege::SystemElevation,
                command,
                None,
                notes,
            )
        }
        Provider::Flatpak => {
            let installed_version = flatpak_installed(runner, query.id);
            let candidate_version = flatpak_candidate(runner, query.remote, query.id);
            (
                installed_version.is_some(),
                installed_version.clone(),
                candidate_version.clone(),
                if installed_version.is_some() {
                    Action::Adopt
                } else if candidate_version.is_some() {
                    Action::Install
                } else {
                    Action::Unavailable
                },
                Privilege::User,
                vec![
                    "flatpak".to_owned(),
                    "install".to_owned(),
                    "--user".to_owned(),
                    "--noninteractive".to_owned(),
                    query.remote.to_owned(),
                    query.id.to_owned(),
                ],
                None,
                vec!["Flatpak installs per-user; no system elevation.".to_owned()],
            )
        }
    };
    Ok(Plan {
        provider: query.provider,
        id: query.id.to_owned(),
        kind: query.kind,
        installed,
        installed_version,
        candidate_version,
        action,
        ownership: if matches!(query.provider, Provider::Homebrew | Provider::Flatpak) {
            Ownership::Adapter
        } else {
            Ownership::External
        },
        rollback: match query.provider {
            Provider::Homebrew | Provider::Flatpak => Rollback::PreviousGeneration,
            Provider::Apt | Provider::Pacman => Rollback::ManagerManaged,
        },
        privilege,
        command,
        simulation,
        notes,
    })
}

/// Execute only user-space installs. System managers return a privileged plan
/// for the approved host installer; this function never calls sudo/pkexec.
pub fn install_with(runner: &impl Runner, plan: &Plan, yes: bool) -> Result<()> {
    if !yes {
        bail!("explicit --yes is required to install");
    }
    if plan.action == Action::Adopt {
        bail!(
            "{} is already installed; adoption does not own uninstall",
            plan.id
        );
    }
    if plan.privilege == Privilege::SystemElevation {
        bail!(
            "{} requires system elevation; hand this plan to the approved host installer: {:?}",
            plan.provider.as_str(),
            plan.command
        );
    }
    let (program, args) = plan
        .command
        .split_first()
        .context("empty install command")?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = runner.run(program, &args)?;
    if !result.success {
        bail!(
            "{} install failed: {}",
            plan.provider.as_str(),
            result.stderr.trim()
        );
    }
    Ok(())
}

pub fn cli(args: &[String]) -> Result<()> {
    let Some(action) = args.first().map(String::as_str) else {
        bail!("usage: loam package detect|plan|install ...");
    };
    let mut provider = None;
    let mut id = None;
    let mut kind = Kind::Package;
    let mut remote = "flathub";
    let mut aur_reviewed = false;
    let mut yes = false;
    let mut json = false;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--provider" => {
                provider = Some(Provider::parse(
                    args.get(index + 1).context("--provider VALUE")?,
                )?);
                index += 2;
            }
            "--id" => {
                id = Some(args.get(index + 1).context("--id VALUE")?.as_str());
                index += 2;
            }
            "--kind" => {
                kind = Kind::parse(args.get(index + 1).context("--kind VALUE")?)?;
                index += 2;
            }
            "--remote" => {
                remote = args.get(index + 1).context("--remote VALUE")?;
                index += 2;
            }
            "--aur-reviewed" => {
                aur_reviewed = true;
                index += 1;
            }
            "--yes" => {
                yes = true;
                index += 1;
            }
            "--json" => {
                json = true;
                index += 1;
            }
            other => bail!("unknown package option {other:?}"),
        }
    }
    let runner = SystemRunner;
    match action {
        "detect" => {
            let entries = detect_with(&runner);
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else {
                for entry in entries {
                    println!(
                        "{:<10} {:<6} {}{}",
                        entry.provider.as_str(),
                        if entry.available { "yes" } else { "no" },
                        entry.version.unwrap_or_default(),
                        if entry.omarchy { " (omarchy)" } else { "" }
                    );
                }
            }
        }
        "plan" => {
            let provider = provider.context("--provider is required")?;
            let id = id.context("--id is required")?;
            if provider == Provider::Flatpak && kind == Kind::Package {
                kind = Kind::Flatpak;
            }
            let plan = plan_with(
                &runner,
                &Query {
                    provider,
                    id,
                    kind,
                    aur_reviewed,
                    remote,
                },
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&plan)?);
            } else {
                println!(
                    "{:<10} {} {:?} installed={} candidate={:?} privilege={:?} rollback={:?}",
                    plan.provider.as_str(),
                    plan.id,
                    plan.action,
                    plan.installed,
                    plan.candidate_version,
                    plan.privilege,
                    plan.rollback
                );
                if !plan.command.is_empty() {
                    println!("  command: {}", plan.command.join(" "));
                }
                for note in &plan.notes {
                    println!("  note: {note}");
                }
            }
        }
        "install" => {
            let provider = provider.context("--provider is required")?;
            let id = id.context("--id is required")?;
            if provider == Provider::Flatpak && kind == Kind::Package {
                kind = Kind::Flatpak;
            }
            let plan = plan_with(
                &runner,
                &Query {
                    provider,
                    id,
                    kind,
                    aur_reviewed,
                    remote,
                },
            )?;
            install_with(&runner, &plan, yes)?;
            println!("installed {} via {}", plan.id, plan.provider.as_str());
        }
        other => bail!("unknown package command {other:?}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct FakeRunner {
        answers: BTreeMap<String, CommandResult>,
        calls: RefCell<Vec<String>>,
    }
    impl FakeRunner {
        fn new(answers: &[(&str, &str)]) -> Self {
            Self {
                answers: answers
                    .iter()
                    .map(|(key, value)| {
                        (
                            (*key).to_owned(),
                            CommandResult {
                                success: true,
                                stdout: (*value).to_owned(),
                                stderr: String::new(),
                            },
                        )
                    })
                    .collect(),
                calls: RefCell::new(Vec::new()),
            }
        }
    }
    impl Runner for FakeRunner {
        fn run(&self, program: &str, args: &[&str]) -> Result<CommandResult> {
            let key = format!("{} {}", program, args.join(" "));
            self.calls.borrow_mut().push(key.clone());
            Ok(self.answers.get(&key).cloned().unwrap_or(CommandResult {
                success: false,
                stdout: String::new(),
                stderr: "not found".into(),
            }))
        }
    }

    #[test]
    fn apt_plan_is_read_only_and_external() {
        let runner = FakeRunner::new(&[
            (
                "apt-cache policy bash",
                "bash:\n  Installed: (none)\n  Candidate: 5.3-1\n  Version table:\n",
            ),
            (
                "apt-get --simulate --quiet install bash",
                "Inst bash (5.3-1)\n",
            ),
        ]);
        let plan = plan_with(
            &runner,
            &Query {
                provider: Provider::Apt,
                id: "bash",
                kind: Kind::Package,
                aur_reviewed: false,
                remote: "flathub",
            },
        )
        .unwrap();
        assert_eq!(plan.action, Action::Install);
        assert_eq!(plan.ownership, Ownership::External);
        assert_eq!(plan.rollback, Rollback::ManagerManaged);
        assert_eq!(plan.privilege, Privilege::SystemElevation);
        assert!(plan.simulation.is_some());
        assert!(install_with(&runner, &plan, true).is_err());
        assert!(
            !runner
                .calls
                .borrow()
                .iter()
                .any(|call| call.starts_with("apt-get install"))
        );
    }

    #[test]
    fn brew_plan_adopts_existing_package() {
        let runner = FakeRunner::new(&[
            ("brew list --versions blender", "blender 4.5.0\n"),
            (
                "brew info --json=v2 --cask blender",
                r#"{"casks":[{"version":"4.5.0"}]}"#,
            ),
        ]);
        let plan = plan_with(
            &runner,
            &Query {
                provider: Provider::Homebrew,
                id: "blender",
                kind: Kind::Cask,
                aur_reviewed: false,
                remote: "flathub",
            },
        )
        .unwrap();
        assert_eq!(plan.action, Action::Adopt);
        assert_eq!(plan.ownership, Ownership::Adapter);
        assert_eq!(plan.privilege, Privilege::User);
        assert_eq!(plan.command, vec!["brew", "install", "--cask", "blender"]);
    }

    #[test]
    fn flatpak_plan_is_per_user() {
        let runner = FakeRunner::new(&[
            (
                "flatpak list --app --columns=application,version",
                "org.blender.Blender\t4.5.0\n",
            ),
            (
                "flatpak remote-info --user flathub org.blender.Blender",
                "Version: 4.5.0\n",
            ),
        ]);
        let plan = plan_with(
            &runner,
            &Query {
                provider: Provider::Flatpak,
                id: "org.blender.Blender",
                kind: Kind::Flatpak,
                aur_reviewed: false,
                remote: "flathub",
            },
        )
        .unwrap();
        assert_eq!(plan.action, Action::Adopt);
        assert_eq!(plan.privilege, Privilege::User);
        assert!(plan.command.iter().any(|arg| arg == "--user"));
    }

    #[test]
    fn aur_requires_reviewed_opt_in() {
        let runner = FakeRunner::new(&[]);
        let id = "some-aur-package";
        let query = Query {
            provider: Provider::Pacman,
            id,
            kind: Kind::Aur,
            aur_reviewed: false,
            remote: "flathub",
        };
        assert!(plan_with(&runner, &query).is_err());
    }
}
