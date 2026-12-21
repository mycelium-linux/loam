//! The `spore.soil` manifest, read for the fields a host needs before install.
//!
//! `spore.toml` is the installed-package manifest. `spore.soil` is the source
//! manifest a Soil package carries while it is being built and edited: the same
//! identity, surface and anycast facts in the language the package is written
//! in. A host should not have to translate one into the other just to serve a
//! declared web surface or publish its lease.
//!
//! This reader is deliberately a reader, not an evaluator. It recognizes the
//! data forms below and ignores everything else, so a build directive cannot
//! turn manifest discovery into code execution.
//!
//! ```soil
//! (spore
//!   (id "org.mycelium.web")
//!   (version "0.1.0")
//!   (module "module.wasm")
//!   (anycast
//!     (name "web")
//!     (kind "web")
//!     (alpns ("soil/http/1"))
//!     (ttl_secs 240))
//!   (surfaces
//!     (surface "web" (kind "web") (entry "index.html")))
//!   ;; A command is an entrypoint too: the runner calls wasi:cli/run on it.
//!   (commands
//!     (command (name "say") (summary "print one line") (module "bin/say.wasm"))))
//! ```

use super::{
    Action, Anycast, Error, MAX_LEASE_SECS, Operation, OperationEffect, OperationRisk, Result,
    SporeCommand, Surface, SurfaceKind, default_lease_secs,
};
use std::collections::BTreeSet;

const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_MANIFEST_DEPTH: usize = 64;
const MAX_MANIFEST_FORMS: usize = 2_048;
const MAX_FIELD_BYTES: usize = 16 * 1024;

/// The subset of a `spore.soil` manifest a daemon needs to route a surface.
#[derive(Debug, Clone)]
pub struct SoilManifest {
    pub schema: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    /// Listing facts carried by the source manifest. Optional because the
    /// reader existed before these fields did; `Manifest::from_soil` fills
    /// honest defaults when they are absent.
    pub license: Option<String>,
    pub summary: Option<String>,
    pub homepage: Option<String>,
    pub description: Option<String>,
    pub module: Option<String>,
    pub anycast: Option<Anycast>,
    pub surfaces: Vec<Surface>,
    /// Declared grants: the request half of consent. The host decides.
    pub grants: std::collections::BTreeMap<String, String>,
    /// The bounded workspace prefix a web surface may address.
    pub web: Option<crate::spore::Web>,
    /// Commands this Spore installs into a shell's virtual PATH.
    pub commands: Vec<SporeCommand>,
    /// Declared actions this Spore offers to the action bus.
    pub actions: Vec<Action>,
    /// Declarative operations projected to CLI and MCP.
    pub operations: Vec<Operation>,
}

impl SoilManifest {
    /// Read one `(spore ...)` form.
    pub fn parse(source: &str) -> Result<Self> {
        let forms = parse_sexps(source).map_err(Error::Invalid)?;
        let spore = forms
            .iter()
            .find_map(|form| match form {
                Sexp::List(items)
                    if matches!(items.first(), Some(Sexp::Atom(name)) if name == "spore") =>
                {
                    Some(items)
                }
                _ => None,
            })
            .ok_or_else(|| Error::Invalid("spore.soil has no (spore ...) form".into()))?;

        let mut schema = None;
        let mut id = None;
        let mut name = None;
        let mut version = None;
        let mut license = None;
        let mut summary = None;
        let mut homepage = None;
        let mut description = None;
        let mut module = None;
        let mut anycast = None;
        let mut surfaces = Vec::new();
        let mut grants = std::collections::BTreeMap::new();
        let mut web = None;
        let mut commands = Vec::new();
        let mut actions = Vec::new();
        let mut operations = Vec::new();
        let mut seen = BTreeSet::new();
        for field in spore.iter().skip(1) {
            let Sexp::List(items) = field else {
                return Err(Error::Invalid("spore field must be a list".into()));
            };
            let Some(Sexp::Atom(key)) = items.first() else {
                return Err(Error::Invalid("spore field needs a name".into()));
            };
            if !seen.insert(key.clone()) {
                return Err(Error::Invalid(format!("duplicate spore field {key:?}")));
            }
            match key.as_str() {
                "schema" => schema = Some(number(items.get(1), "schema")?),
                "id" => id = string(items.get(1)),
                "name" => name = string(items.get(1)),
                "version" => version = string(items.get(1)),
                "license" => license = string(items.get(1)),
                "summary" => summary = string(items.get(1)),
                "homepage" => homepage = string(items.get(1)),
                "description" => description = string(items.get(1)),
                "module" => module = string(items.get(1)),
                "anycast" => anycast = parse_anycast(items)?,
                "surfaces" => surfaces = parse_surfaces(items)?,
                // (commands (command (name "say") (summary "…") (module "bin/say.wasm")) ...)
                "commands" => commands = parse_commands(items)?,
                "actions" => actions = parse_actions(items)?,
                "operations" => operations = parse_operations(items)?,
                // (grants ("soil:vfs" "why it is needed") ...)
                "grants" => {
                    let mut grant_names = BTreeSet::new();
                    for grant in items.iter().skip(1) {
                        let Sexp::List(pair) = grant else {
                            return Err(Error::Invalid(
                                "grant must be a (name reason) pair".into(),
                            ));
                        };
                        let Some(name) = string(pair.first()) else {
                            return Err(Error::Invalid("grant needs a name".into()));
                        };
                        if !grant_names.insert(name.clone()) {
                            return Err(Error::Invalid(format!("duplicate grant {name:?}")));
                        }
                        let reason = string(pair.get(1)).unwrap_or_default();
                        grants.insert(name, reason);
                    }
                }
                // (web (vfs-root "studio") (template "web/ui.soil"))
                "web" => {
                    let mut web_seen = BTreeSet::new();
                    let mut parsed = web.take().unwrap_or(crate::spore::Web {
                        vfs_root: String::new(),
                        template: None,
                    });
                    for field in items.iter().skip(1) {
                        let Sexp::List(pair) = field else {
                            return Err(Error::Invalid("web field must be a list".into()));
                        };
                        let Some(Sexp::Atom(key)) = pair.first() else {
                            return Err(Error::Invalid("web field needs a name".into()));
                        };
                        if !web_seen.insert(key.clone()) {
                            return Err(Error::Invalid(format!("duplicate web field {key:?}")));
                        }
                        match key.as_str() {
                            "vfs-root" => {
                                let value = string(pair.get(1)).ok_or_else(|| {
                                    Error::Invalid("web vfs-root needs a value".into())
                                })?;
                                if !value.is_empty() && !safe_relative(&value) {
                                    return Err(Error::Invalid(format!(
                                        "web vfs-root {value:?} is not a bounded relative path"
                                    )));
                                }
                                parsed.vfs_root = value;
                            }
                            "template" => {
                                let value = string(pair.get(1)).ok_or_else(|| {
                                    Error::Invalid("web template needs a value".into())
                                })?;
                                if !safe_relative(&value) {
                                    return Err(Error::Invalid(format!(
                                        "web template {value:?} is not a bounded relative path"
                                    )));
                                }
                                parsed.template = Some(value);
                            }
                            other => {
                                return Err(Error::Invalid(format!("unknown web field {other:?}")));
                            }
                        }
                    }
                    web = Some(parsed);
                }
                // Spore v0 draft fields (soil-lang docs/spore-v0.md): accept
                // and normalize instead of rejecting the whole manifest.
                // `requires` is the signed grant request, same shape as
                // `grants` but versioned capability names; strip the
                // version/interface suffix to the grant namespace.
                "kind" => {
                    if string(items.get(1)).as_deref() != Some("spore") {
                        return Err(Error::Invalid("spore kind must be \"spore\"".into()));
                    }
                }
                "world" | "wit" | "distribution" | "source" | "docs" => {}
                "requires" => {
                    for grant in items.iter().skip(1) {
                        let Sexp::List(pair) = grant else {
                            return Err(Error::Invalid(
                                "requires entry must be a (name reason) pair".into(),
                            ));
                        };
                        let Some(name) = string(pair.first()) else {
                            return Err(Error::Invalid("requires entry needs a name".into()));
                        };
                        // soil:records/records@0.1.0 -> soil:records;
                        // wasi:cli -> wasi:cli (host-provided, still recorded)
                        let namespace = name
                            .split('@')
                            .next()
                            .unwrap_or(&name)
                            .split('/')
                            .take(2)
                            .collect::<Vec<_>>()
                            .join("/");
                        let namespace = match namespace.split_once(':') {
                            Some((pkg, rest)) => {
                                format!("{pkg}:{}", rest.split('/').next().unwrap_or(rest))
                            }
                            None => namespace,
                        };
                        let reason = string(pair.get(1)).unwrap_or_default();
                        grants.entry(namespace).or_insert(reason);
                    }
                }
                other => {
                    return Err(Error::Invalid(format!("unknown spore field {other:?}")));
                }
            }
        }

        let schema = schema.unwrap_or(1);
        if schema != 1 {
            return Err(Error::Invalid(format!(
                "spore.soil schema {schema} is not 1"
            )));
        }
        let id = id.ok_or_else(|| Error::Invalid("spore.soil has no id".into()))?;
        let version = version.ok_or_else(|| Error::Invalid("spore.soil has no version".into()))?;
        let name = name.unwrap_or_else(|| default_name(&id));
        if let Some(path) = &module
            && !safe_relative(path)
        {
            return Err(Error::Invalid(format!(
                "module path {path:?} is not a bounded relative path"
            )));
        }
        Ok(Self {
            schema,
            id,
            name,
            version,
            license,
            summary,
            homepage,
            description,
            module,
            anycast,
            surfaces,
            grants,
            web,
            commands,
            actions,
            operations,
        })
    }
}

/// A package name derived from an id when the manifest does not spell one out.
fn default_name(id: &str) -> String {
    id.rsplit_once(':')
        .map(|(_, name)| name)
        .or_else(|| id.rsplit_once('/').map(|(_, name)| name))
        .or_else(|| id.rsplit_once('.').map(|(_, name)| name))
        .unwrap_or(id)
        .to_owned()
}

fn parse_anycast(items: &[Sexp]) -> Result<Option<Anycast>> {
    if items.len() == 1 {
        return Ok(None);
    }
    let mut name = None;
    let mut kind = None;
    let mut alpns = Vec::new();
    let mut ttl_secs = default_lease_secs();
    let mut seen = BTreeSet::new();
    for item in items.iter().skip(1) {
        let Sexp::List(pair) = item else {
            return Err(Error::Invalid("anycast field must be a list".into()));
        };
        let Some(Sexp::Atom(key)) = pair.first() else {
            return Err(Error::Invalid("anycast field needs a name".into()));
        };
        if !seen.insert(key.clone()) {
            return Err(Error::Invalid(format!("duplicate anycast field {key:?}")));
        }
        match key.as_str() {
            "name" => name = string(pair.get(1)),
            "kind" => kind = string(pair.get(1)),
            "alpns" => alpns = strings(pair.get(1)),
            "ttl_secs" | "ttl-secs" => {
                ttl_secs = number(pair.get(1), "anycast ttl_secs")? as u64;
            }
            other => return Err(Error::Invalid(format!("unknown anycast field {other:?}"))),
        }
    }
    let name = name.ok_or_else(|| Error::Invalid("anycast needs a name".into()))?;
    let kind = kind.ok_or_else(|| Error::Invalid("anycast needs a kind".into()))?;
    if ttl_secs == 0 || ttl_secs > MAX_LEASE_SECS {
        return Err(Error::Invalid(format!(
            "anycast ttl_secs {ttl_secs} must be 1..={MAX_LEASE_SECS}"
        )));
    }
    Ok(Some(Anycast {
        name,
        kind,
        alpns,
        ttl_secs,
    }))
}

fn parse_surfaces(items: &[Sexp]) -> Result<Vec<Surface>> {
    let mut surfaces = Vec::new();
    let mut names = BTreeSet::new();
    for item in items.iter().skip(1) {
        let Sexp::List(surface) = item else {
            return Err(Error::Invalid("surface must be a list".into()));
        };
        let Some(Sexp::Atom(head)) = surface.first() else {
            return Err(Error::Invalid("surface needs a name".into()));
        };
        if head != "surface" {
            return Err(Error::Invalid(format!("unknown surface form {head:?}")));
        }
        let name =
            string(surface.get(1)).ok_or_else(|| Error::Invalid("surface needs a name".into()))?;
        if !safe_relative(&name) {
            return Err(Error::Invalid(format!(
                "surface name {name:?} is not a bounded id"
            )));
        }
        if !names.insert(name.clone()) {
            return Err(Error::Invalid(format!("duplicate surface {name:?}")));
        }
        let mut kind = None;
        let mut entry = None;
        let mut requires = None;
        let mut seen = BTreeSet::new();
        for field in surface.iter().skip(2) {
            let Sexp::List(pair) = field else {
                return Err(Error::Invalid("surface field must be a list".into()));
            };
            let Some(Sexp::Atom(key)) = pair.first() else {
                return Err(Error::Invalid("surface field needs a name".into()));
            };
            if !seen.insert(key.clone()) {
                return Err(Error::Invalid(format!("duplicate surface field {key:?}")));
            }
            match key.as_str() {
                "kind" => {
                    let value = string(pair.get(1))
                        .ok_or_else(|| Error::Invalid("surface kind needs a value".into()))?;
                    kind = SurfaceKind::parse(&value);
                }
                "entry" => {
                    let value = string(pair.get(1))
                        .ok_or_else(|| Error::Invalid("surface entry needs a value".into()))?;
                    if !safe_relative(&value) {
                        return Err(Error::Invalid(format!(
                            "surface entry {value:?} is not a bounded relative path"
                        )));
                    }
                    entry = Some(value);
                }
                "assets" => {
                    let assets = string(pair.get(1))
                        .ok_or_else(|| Error::Invalid("surface assets needs a value".into()))?;
                    let value = if assets.ends_with('/') {
                        format!("{assets}index.html")
                    } else {
                        assets
                    };
                    if !safe_relative(&value) {
                        return Err(Error::Invalid(format!(
                            "surface assets {value:?} is not a bounded relative path"
                        )));
                    }
                    entry = Some(value);
                }
                "requires" => requires = string(pair.get(1)),
                // A command/world surface may name its WIT world; this reader
                // routes presentation and does not need the world name.
                "world" => {}
                other => return Err(Error::Invalid(format!("unknown surface field {other:?}"))),
            }
        }
        let Some(kind) = kind.or_else(|| SurfaceKind::parse(&name)) else {
            // A source manifest may declare a build-only surface. It has no
            // host route here, but it must still be a known kind.
            continue;
        };
        surfaces.push(Surface {
            name,
            kind,
            entry,
            requires,
        });
    }
    Ok(surfaces)
}

/// One `(command …)` per command: the name a shell resolves, one line of help,
/// and the component the runner calls `wasi:cli/run` on.
///
/// There is deliberately no per-command grant list. Consent is the Spore's
/// `grants` section: a command is a face of the package, not a second policy.
fn parse_commands(items: &[Sexp]) -> Result<Vec<SporeCommand>> {
    let mut commands = Vec::new();
    let mut names = BTreeSet::new();
    for item in items.iter().skip(1) {
        let Sexp::List(command) = item else {
            return Err(Error::Invalid("command must be a list".into()));
        };
        let Some(Sexp::Atom(head)) = command.first() else {
            return Err(Error::Invalid("command needs a name".into()));
        };
        if head != "command" {
            return Err(Error::Invalid(format!("unknown command form {head:?}")));
        }
        let (mut name, mut summary, mut module) = (None, None, None);
        let mut seen = BTreeSet::new();
        for field in command.iter().skip(1) {
            let Sexp::List(pair) = field else {
                return Err(Error::Invalid("command field must be a list".into()));
            };
            let Some(Sexp::Atom(key)) = pair.first() else {
                return Err(Error::Invalid("command field needs a name".into()));
            };
            if !seen.insert(key.clone()) {
                return Err(Error::Invalid(format!("duplicate command field {key:?}")));
            }
            match key.as_str() {
                "name" => name = string(pair.get(1)),
                "summary" => summary = string(pair.get(1)),
                "module" => module = string(pair.get(1)),
                other => return Err(Error::Invalid(format!("unknown command field {other:?}"))),
            }
        }
        let name = name.ok_or_else(|| Error::Invalid("command needs a name".into()))?;
        if !names.insert(name.clone()) {
            return Err(Error::Invalid(format!("duplicate command {name:?}")));
        }
        let summary =
            summary.ok_or_else(|| Error::Invalid(format!("command {name:?} needs a summary")))?;
        let module =
            module.ok_or_else(|| Error::Invalid(format!("command {name:?} needs a module")))?;
        if !module.ends_with(".wasm") || !safe_relative(&module) {
            return Err(Error::Invalid(format!(
                "command {name:?} module must be a bounded .wasm path"
            )));
        }
        commands.push(SporeCommand {
            name,
            summary,
            module,
        });
    }
    Ok(commands)
}

fn parse_bool(value: Option<&Sexp>, field: &str) -> Result<bool> {
    match string(value).as_deref() {
        Some("true" | "#t" | "1") => Ok(true),
        Some("false" | "#f" | "0") => Ok(false),
        _ => Err(Error::Invalid(format!("{field} must be a boolean"))),
    }
}

/// Declared actions this Spore offers to the action bus.
///
/// ```soil
/// (actions
///   (action (id "mail.read") (title "Mark read") (input "mail/thread-ref@1")
///           (requires ("soil:records.write")) (callers ("human" "agent"))
///           (expose ("ui" "mcp")) (idempotent #t)))
/// ```
fn parse_actions(items: &[Sexp]) -> Result<Vec<Action>> {
    let mut actions = Vec::new();
    let mut ids = BTreeSet::new();
    for item in items.iter().skip(1) {
        let Sexp::List(action) = item else {
            return Err(Error::Invalid("action must be a list".into()));
        };
        let Some(Sexp::Atom(head)) = action.first() else {
            return Err(Error::Invalid("action needs a name".into()));
        };
        if head != "action" {
            return Err(Error::Invalid(format!("unknown action form {head:?}")));
        }
        let (mut id, mut title, mut input) = (None, None, None);
        let mut requires = Vec::new();
        let mut callers = Vec::new();
        let mut expose = Vec::new();
        let mut idempotent = false;
        let mut seen = BTreeSet::new();
        for field in action.iter().skip(1) {
            let Sexp::List(pair) = field else {
                return Err(Error::Invalid("action field must be a list".into()));
            };
            let Some(Sexp::Atom(key)) = pair.first() else {
                return Err(Error::Invalid("action field needs a name".into()));
            };
            if !seen.insert(key.clone()) {
                return Err(Error::Invalid(format!("duplicate action field {key:?}")));
            }
            match key.as_str() {
                "id" => id = string(pair.get(1)),
                "title" => title = string(pair.get(1)),
                "input" => input = string(pair.get(1)),
                "requires" => requires = strings(pair.get(1)),
                "callers" => callers = strings(pair.get(1)),
                "expose" => expose = strings(pair.get(1)),
                "idempotent" => idempotent = parse_bool(pair.get(1), "action idempotent")?,
                other => return Err(Error::Invalid(format!("unknown action field {other:?}"))),
            }
        }
        let id = id.ok_or_else(|| Error::Invalid("action needs an id".into()))?;
        if !ids.insert(id.clone()) {
            return Err(Error::Invalid(format!("duplicate action {id:?}")));
        }
        let title = title.ok_or_else(|| Error::Invalid(format!("action {id:?} needs a title")))?;
        let input =
            input.ok_or_else(|| Error::Invalid(format!("action {id:?} needs an input schema")))?;
        actions.push(Action {
            id,
            title,
            input,
            requires,
            callers,
            expose,
            idempotent,
        });
    }
    Ok(actions)
}

/// Typed operations projected to the CLI and MCP.
///
/// ```soil
/// (operations
///   (operation (name "pulse.cron.put") (summary "Create or update a cron")
///              (input "pulse/cron-put@1") (effect "write") (risk "medium")
///              (requires ("soil:records")) (resource "records:pulse.cron")
///              (expose ("cli" "mcp")) (idempotent #t)
///              (command "pulse") (action "pulse.cron.put")))
/// ```
fn parse_operations(items: &[Sexp]) -> Result<Vec<Operation>> {
    let mut operations = Vec::new();
    let mut names = BTreeSet::new();
    for item in items.iter().skip(1) {
        let Sexp::List(operation) = item else {
            return Err(Error::Invalid("operation must be a list".into()));
        };
        let Some(Sexp::Atom(head)) = operation.first() else {
            return Err(Error::Invalid("operation needs a name".into()));
        };
        if head != "operation" {
            return Err(Error::Invalid(format!("unknown operation form {head:?}")));
        }
        let (mut name, mut summary, mut input, mut effect) = (None, None, None, None);
        let mut output = None;
        let mut risk = OperationRisk::Low;
        let mut requires = Vec::new();
        let mut resource = None;
        let mut expose = Vec::new();
        let mut idempotent = false;
        let mut command = None;
        let mut action = None;
        let mut seen = BTreeSet::new();
        for field in operation.iter().skip(1) {
            let Sexp::List(pair) = field else {
                return Err(Error::Invalid("operation field must be a list".into()));
            };
            let Some(Sexp::Atom(key)) = pair.first() else {
                return Err(Error::Invalid("operation field needs a name".into()));
            };
            if !seen.insert(key.clone()) {
                return Err(Error::Invalid(format!("duplicate operation field {key:?}")));
            }
            match key.as_str() {
                "name" => name = string(pair.get(1)),
                "summary" => summary = string(pair.get(1)),
                "input" => input = string(pair.get(1)),
                "output" => output = string(pair.get(1)),
                "effect" => {
                    effect = Some(match string(pair.get(1)).as_deref() {
                        Some("read") => OperationEffect::Read,
                        Some("write") => OperationEffect::Write,
                        Some("external") => OperationEffect::External,
                        other => {
                            return Err(Error::Invalid(format!(
                                "operation effect {other:?} must be read, write or external"
                            )));
                        }
                    });
                }
                "risk" => {
                    risk = match string(pair.get(1)).as_deref() {
                        Some("low") => OperationRisk::Low,
                        Some("medium") => OperationRisk::Medium,
                        Some("high") => OperationRisk::High,
                        other => {
                            return Err(Error::Invalid(format!(
                                "operation risk {other:?} must be low, medium or high"
                            )));
                        }
                    };
                }
                "requires" => requires = strings(pair.get(1)),
                "resource" => resource = string(pair.get(1)),
                "expose" => expose = strings(pair.get(1)),
                "idempotent" => idempotent = parse_bool(pair.get(1), "operation idempotent")?,
                "command" => command = string(pair.get(1)),
                "action" => action = string(pair.get(1)),
                other => return Err(Error::Invalid(format!("unknown operation field {other:?}"))),
            }
        }
        let name = name.ok_or_else(|| Error::Invalid("operation needs a name".into()))?;
        if !names.insert(name.clone()) {
            return Err(Error::Invalid(format!("duplicate operation {name:?}")));
        }
        let summary =
            summary.ok_or_else(|| Error::Invalid(format!("operation {name:?} needs a summary")))?;
        let input = input
            .ok_or_else(|| Error::Invalid(format!("operation {name:?} needs an input schema")))?;
        let effect =
            effect.ok_or_else(|| Error::Invalid(format!("operation {name:?} needs an effect")))?;
        operations.push(Operation {
            name,
            summary,
            input,
            output,
            effect,
            risk,
            requires,
            resource,
            expose,
            idempotent,
            command,
            action,
        });
    }
    Ok(operations)
}

fn number(value: Option<&Sexp>, field: &str) -> Result<u32> {
    match value {
        Some(Sexp::Atom(value)) | Some(Sexp::String(value)) => value
            .parse()
            .map_err(|_| Error::Invalid(format!("{field} must be a non-negative integer"))),
        _ => Err(Error::Invalid(format!("{field} needs a number"))),
    }
}

fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_FIELD_BYTES
        && !path.chars().any(char::is_control)
        && !path.starts_with('/')
        && !path.split('/').any(|part| part == "..")
        && !path.contains('\\')
}

pub(crate) fn string(value: Option<&Sexp>) -> Option<String> {
    match value {
        Some(Sexp::String(value)) | Some(Sexp::Atom(value)) => Some(value.clone()),
        _ => None,
    }
}

pub(crate) fn strings(value: Option<&Sexp>) -> Vec<String> {
    match value {
        Some(Sexp::List(values)) => values
            .iter()
            .filter_map(|value| string(Some(value)))
            .collect(),
        Some(value) => string(Some(value)).into_iter().collect(),
        None => Vec::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Sexp {
    Atom(String),
    String(String),
    List(Vec<Sexp>),
}

pub(crate) fn parse_sexps(source: &str) -> std::result::Result<Vec<Sexp>, String> {
    if source.len() > MAX_MANIFEST_BYTES {
        return Err(format!(
            "manifest is {} bytes; limit is {MAX_MANIFEST_BYTES}",
            source.len()
        ));
    }
    let mut stack = vec![Vec::new()];
    let mut chars = source.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        match ch {
            ';' => {
                for (_, next) in chars.by_ref() {
                    if next == '\n' {
                        break;
                    }
                }
            }
            '(' => {
                if stack.len() > MAX_MANIFEST_DEPTH {
                    return Err(format!("manifest nesting exceeds {MAX_MANIFEST_DEPTH}"));
                }
                stack.push(Vec::new());
            }
            ')' => {
                let list = stack.pop().ok_or_else(|| "unbalanced )".to_owned())?;
                stack
                    .last_mut()
                    .ok_or_else(|| "unbalanced )".to_owned())?
                    .push(Sexp::List(list));
            }
            '"' => {
                let mut value = String::new();
                loop {
                    match chars.next().map(|(_, ch)| ch) {
                        Some('"') => break,
                        Some('\\') => match chars.next().map(|(_, ch)| ch) {
                            Some('n') => value.push('\n'),
                            Some('t') => value.push('\t'),
                            Some(ch) => value.push(ch),
                            None => return Err("unterminated string".to_owned()),
                        },
                        Some(ch) => value.push(ch),
                        None => return Err("unterminated string".to_owned()),
                    }
                    if value.len() > MAX_FIELD_BYTES {
                        return Err(format!("manifest string exceeds {MAX_FIELD_BYTES} bytes"));
                    }
                }
                stack
                    .last_mut()
                    .ok_or_else(|| "string outside a form".to_owned())?
                    .push(Sexp::String(value));
            }
            ch if ch.is_whitespace() => {}
            ch => {
                let mut atom = String::from(ch);
                while let Some((_, next)) = chars.peek() {
                    if next.is_whitespace() || matches!(next, '(' | ')' | ';') {
                        break;
                    }
                    atom.push(*next);
                    chars.next();
                    if atom.len() > MAX_FIELD_BYTES {
                        return Err(format!("manifest atom exceeds {MAX_FIELD_BYTES} bytes"));
                    }
                }
                if stack
                    .last()
                    .is_some_and(|items| items.len() >= MAX_MANIFEST_FORMS)
                {
                    return Err(format!("manifest list exceeds {MAX_MANIFEST_FORMS} items"));
                }
                stack
                    .last_mut()
                    .ok_or_else(|| "atom outside a form".to_owned())?
                    .push(Sexp::Atom(atom));
            }
        }
    }
    if stack.len() != 1 {
        return Err("unterminated form".to_owned());
    }
    Ok(stack.pop().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_commands_from_the_soil_manifest() {
        let manifest = SoilManifest::parse(
            r#"
            (spore
              (id "org.mycelium.say")
              (version "0.1.0")
              (grants
                ("soil:time" "stamps its line"))
              (commands
                (command (name "say") (summary "print one line") (module "bin/say.wasm"))))
            "#,
        )
        .expect("a soil manifest");
        assert!(
            manifest.module.is_none(),
            "a command-only Spore has no module"
        );
        assert_eq!(manifest.commands.len(), 1, "{:?}", manifest.commands);
        assert_eq!(manifest.commands[0].name, "say");
        assert_eq!(manifest.commands[0].summary, "print one line");
        assert_eq!(manifest.commands[0].module, "bin/say.wasm");
        assert_eq!(
            manifest.grants.get("soil:time").map(String::as_str),
            Some("stamps its line")
        );
    }

    #[test]
    fn a_command_module_must_be_a_wasm_component() {
        let error = SoilManifest::parse(
            r#"
            (spore
              (id "org.mycelium.say")
              (version "0.1.0")
              (commands (command (name "say") (summary "s") (module "say.lua"))))
            "#,
        )
        .expect_err("a .lua command is not a component");
        assert!(format!("{error}").contains(".wasm"), "{error}");
    }

    #[test]
    fn reads_identity_anycast_and_web_surface() {
        let manifest = SoilManifest::parse(
            r#"
            (spore
              (id "org.mycelium.web")
              (version "0.1.0")
              (module "module.wasm")
              (anycast
                (name "web")
                (kind "web")
                (alpns ("soil/http/1"))
                (ttl_secs 240))
              (surfaces
                (surface "web" (kind "web") (entry "index.html"))))
            "#,
        )
        .expect("a soil manifest");
        assert_eq!(manifest.id, "org.mycelium.web");
        assert_eq!(manifest.name, "web");
        assert_eq!(manifest.version, "0.1.0");
        assert_eq!(manifest.module.as_deref(), Some("module.wasm"));
        let anycast = manifest.anycast.expect("anycast");
        assert_eq!(anycast.name, "web");
        assert_eq!(anycast.kind, "web");
        assert_eq!(anycast.alpns, vec!["soil/http/1"]);
        assert_eq!(anycast.ttl_secs, 240);
        assert_eq!(manifest.surfaces.len(), 1);
        assert_eq!(manifest.surfaces[0].kind, SurfaceKind::Web);
        assert_eq!(manifest.surfaces[0].entry.as_deref(), Some("index.html"));
    }

    #[test]
    fn reads_the_web_root_and_grants_from_the_source_manifest() {
        let manifest = SoilManifest::parse(
            r#"(spore
                 (id "fpl.fabrication-studio")
                 (version "0.1.0")
                 (surfaces
                   (surface "web" (kind "web") (entry "web/index.html"))
                   (surface "cli" (kind "cli") (world "wasi:cli/command@0.2.0")))
                 (web (vfs-root "studio") (template "web/ui.soil"))
                 (grants
                   ("soil:vfs" "read pipeline documents")
                   ("soil:vfs-mut" "save pipeline documents")))"#,
        )
        .expect("a soil manifest");
        let web = manifest.web.expect("web root");
        assert_eq!(web.vfs_root, "studio");
        assert_eq!(web.template.as_deref(), Some("web/ui.soil"));
        assert_eq!(manifest.surfaces.len(), 1);
        assert_eq!(manifest.surfaces[0].kind, SurfaceKind::Web);
        assert!(manifest.grants.contains_key("soil:vfs"));
        assert!(manifest.grants.contains_key("soil:vfs-mut"));
    }

    #[test]
    fn a_dotted_id_keeps_its_last_component_as_the_name() {
        let manifest = SoilManifest::parse("(spore (id \"dev.local:probe\") (version \"0.1.0\"))")
            .expect("a soil manifest");
        assert_eq!(manifest.name, "probe");
        assert!(manifest.anycast.is_none());
    }

    #[test]
    fn a_spore_v0_manifest_parses_and_normalizes_requires() {
        // Shape from soil-lang docs/spore-v0.md (spores/marbles).
        let manifest = SoilManifest::parse(
            r#"(spore
                 (schema 1)
                 (kind "spore")
                 (id "acme:marbles")
                 (version "0.1.0")
                 (world "root:component")
                 (wit "wit/marbles.wit")
                 (module "module.wasm")
                 (distribution "both")
                 (source "source/")
                 (requires
                   ("soil:records/records@0.1.0" "storage")
                   ("wasi:cli" "command-line surface"))
                 (docs (usage "marbles <command>")))"#,
        )
        .expect("a spore v0 manifest");
        assert_eq!(manifest.id, "acme:marbles");
        assert_eq!(manifest.name, "marbles");
        assert!(manifest.grants.contains_key("soil:records"));
        assert!(manifest.grants.contains_key("wasi:cli"));
        // The namespace:name id also survives installed-manifest validation.
        crate::spore::Manifest::from_soil(manifest)
            .expect("normalize")
            .validate()
            .expect("namespace id validates");
        assert!(
            SoilManifest::parse(r#"(spore (kind "widget") (id "acme:x") (version "0.1.0"))"#)
                .is_err(),
            "a non-spore kind is refused"
        );
    }

    #[test]
    fn a_surface_without_a_kind_uses_its_name() {
        let manifest = SoilManifest::parse(
            r#"(spore
                 (id "acme:site") (version "0.1.0")
                 (surfaces (surface "web" (assets "assets/web/"))))"#,
        )
        .expect("a soil manifest");
        assert_eq!(manifest.surfaces[0].kind, SurfaceKind::Web);
        assert_eq!(
            manifest.surfaces[0].entry.as_deref(),
            Some("assets/web/index.html")
        );
    }

    #[test]
    fn refuses_an_anycast_without_a_name_or_kind() {
        assert!(
            SoilManifest::parse(
                r#"(spore (id "acme:site") (version "0.1.0") (anycast (kind "web")))"#
            )
            .is_err()
        );
        assert!(
            SoilManifest::parse(
                r#"(spore (id "acme:site") (version "0.1.0") (anycast (name "site")))"#
            )
            .is_err()
        );
    }
    #[test]
    fn an_equivalent_toml_and_soil_manifest_normalize_semantically() {
        use crate::spore::Manifest;
        let toml = r#"
schema = 1
[spore]
id = "org.mycelium.notes"
name = "notes"
version = "0.1.0"
license = "MIT"
summary = "Personal notes"
[engine]
soil = ">=0.1"
target = "wasm32-wasip2"
[module]
path = "module.wasm"
[launch]
default = "web"
surfaces = ["web"]
[[surfaces]]
name = "web"
kind = "web"
entry = "web/index.html"
[grants]
"soil:vfs" = "read notes"
[web]
vfs_root = "notes"
"#;
        let soil = r#"
(spore
  (schema 1)
  (id "org.mycelium.notes")
  (name "notes")
  (version "0.1.0")
  (license "MIT")
  (summary "Personal notes")
  (module "module.wasm")
  (surfaces (surface "web" (kind "web") (entry "web/index.html")))
  (grants ("soil:vfs" "read notes"))
  (web (vfs-root "notes")))
"#;
        let from_toml = Manifest::parse(toml).expect("toml manifest");
        let from_soil = Manifest::from_soil(SoilManifest::parse(soil).expect("soil manifest"))
            .expect("normalized soil manifest");
        assert_eq!(from_toml.spore.id, from_soil.spore.id);
        assert_eq!(from_toml.spore.name, from_soil.spore.name);
        assert_eq!(from_toml.spore.version, from_soil.spore.version);
        assert_eq!(
            from_toml.module.as_ref().map(|module| &module.path),
            from_soil.module.as_ref().map(|module| &module.path)
        );
        assert_eq!(from_toml.surfaces, from_soil.surfaces);
        assert_eq!(from_toml.grants, from_soil.grants);
        assert_eq!(
            from_toml.web.as_ref().map(|web| &web.vfs_root),
            from_soil.web.as_ref().map(|web| &web.vfs_root)
        );
    }

    #[test]
    fn reads_declared_actions_and_operations() {
        let source = r#"
(spore
  (id "dev.test.ops")
  (version "0.1.0")
  (schema 1)
  (grants ("soil:records" "read the pulse cron collection"))
  (commands (command (name "pulse") (summary "Pulse CLI") (module "bin/pulse.wasm")))
  (actions
    (action (id "pulse.cron.put") (title "Create or update a cron")
            (input "pulse/cron-put@1") (requires ("soil:records"))
            (callers ("human" "agent")) (expose ("ui" "mcp")) (idempotent #t)))
  (operations
    (operation (name "pulse.cron.put") (summary "Create or update a cron")
               (input "pulse/cron-put@1") (effect "write") (risk "medium")
               (requires ("soil:records")) (resource "records:pulse.cron")
               (expose ("cli" "mcp")) (idempotent #t)
               (command "pulse") (action "pulse.cron.put"))))
"#;
        let manifest =
            crate::spore::Manifest::from_soil(SoilManifest::parse(source).unwrap()).unwrap();
        manifest.validate().expect("valid operations");
        assert_eq!(manifest.actions.len(), 1);
        assert!(manifest.actions[0].idempotent);
        assert_eq!(manifest.actions[0].expose, vec!["ui", "mcp"]);
        assert_eq!(manifest.operations.len(), 1);
        let operation = &manifest.operations[0];
        assert_eq!(operation.name, "pulse.cron.put");
        assert_eq!(operation.effect, crate::spore::OperationEffect::Write);
        assert_eq!(operation.risk, crate::spore::OperationRisk::Medium);
        assert_eq!(operation.resource.as_deref(), Some("records:pulse.cron"));
        assert_eq!(operation.expose, vec!["cli", "mcp"]);
        assert_eq!(operation.command.as_deref(), Some("pulse"));
        assert_eq!(operation.action.as_deref(), Some("pulse.cron.put"));
    }

    #[test]
    fn reads_existing_repository_soil_manifests() {
        let home = include_str!("../../../../examples/spores/home/spore.soil");
        let stream = include_str!("../../fixtures/stream-echo/spore.soil");
        let home = SoilManifest::parse(home).expect("home spore.soil");
        let stream = SoilManifest::parse(stream).expect("stream-echo spore.soil");
        assert_eq!(home.id, "org.mycelium.home");
        assert_eq!(home.schema, 1);
        assert_eq!(home.web.expect("home web root").vfs_root, "");
        assert!(home.grants.contains_key("soil:vfs"));
        assert_eq!(stream.commands.len(), 1);
        assert_eq!(stream.commands[0].name, "stream-echo");
        assert_eq!(stream.schema, 1);
    }

    #[test]
    fn rejects_duplicate_unknown_and_unsafe_fields() {
        for source in [
            r#"(spore (id "a:b") (id "a:c") (version "0.1.0"))"#,
            r#"(spore (id "a:b") (version "0.1.0") (surprise "x"))"#,
            r#"(spore (id "a:b") (version "0.1.0")
                  (surfaces (surface "web" (kind "web")) (surface "web" (kind "web"))))"#,
            r#"(spore (id "a:b") (version "0.1.0") (module "../escape.wasm"))"#,
            r#"(spore (id "a:b") (version "0.1.0") (web (vfs-root "../fpl")))"#,
            r#"(spore (id "a:b") (version "0.1.0") (grants ("soil:vfs" "a") ("soil:vfs" "b")))"#,
            r#"(spore (id "a:b") (version "0.1.0") (schema 2))"#,
        ] {
            assert!(SoilManifest::parse(source).is_err(), "accepted {source}");
        }
    }

    #[test]
    fn bounds_manifest_size_depth_and_atom_length() {
        let oversized = format!(
            r#"(spore (id "a:b") (version "0.1.0")) ;{}"#,
            "x".repeat(super::MAX_MANIFEST_BYTES)
        );
        assert!(SoilManifest::parse(&oversized).is_err());
        let deep = format!(
            r#"(spore (id "a:b") (version "0.1.0") {}{})"#,
            "(".repeat(super::MAX_MANIFEST_DEPTH + 2),
            ")".repeat(super::MAX_MANIFEST_DEPTH + 2)
        );
        assert!(SoilManifest::parse(&deep).is_err());
        let atom = format!(
            r#"(spore (id "a:b") (version "0.1.0") (summary "{}"))"#,
            "x".repeat(super::MAX_FIELD_BYTES + 1)
        );
        assert!(SoilManifest::parse(&atom).is_err());
    }
}
