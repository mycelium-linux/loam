//! Authorized outward projection of a live image's WIT exports.
//!
//! This is the missing seam opposite `soil:mcp`: a component exports a WIT
//! capability, and a host reads that export from the compiled component type,
//! applies an operator-owned export policy, and calls the export through the
//! same live `Store` used by the image REPL. It is not a second registry and it
//! does not infer authority from the package: the policy names the interface,
//! function, effect and content mapping.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wit_parser::{Function, FunctionKind, Handle, Resolve, Type, TypeDefKind, TypeId, WorldItem};

/// A declared projection effect. This slice refuses writes at the projection
/// seam; the capability may still be invoked by its normal host caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Effect {
    Read,
    Mutating,
}

/// How an authorized result is represented to MCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Content {
    /// JSON text plus `structuredContent`.
    Json,
    /// `list<u8>` rendered as an MCP `image` content block.
    Image,
    /// `list<u8>` rendered as an MCP `audio` content block.
    Audio,
    /// A string URI rendered as an MCP `resource_link` content block.
    ResourceLink,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportPolicy {
    pub interface: String,
    pub function: String,
    #[serde(default = "default_effect")]
    pub effect: Effect,
    #[serde(default = "default_content")]
    pub content: Content,
    /// Required for image/audio. Never inferred from a function name.
    #[serde(default)]
    pub mime_type: Option<String>,
    /// Bound checked before any bytes are copied into a result.
    #[serde(default = "default_max_bytes")]
    pub max_bytes: usize,
}

fn default_effect() -> Effect {
    Effect::Read
}
fn default_content() -> Content {
    Content::Json
}
fn default_max_bytes() -> usize {
    4 * 1024 * 1024
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub schema_version: u32,
    pub principals: BTreeMap<String, Vec<String>>,
    pub exports: Vec<ExportPolicy>,
}

impl Policy {
    pub fn load(path: &std::path::Path) -> Result<Self> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("read MCP projection policy {}", path.display()))?;
        let policy: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse MCP projection policy {}", path.display()))?;
        policy.validate()?;
        Ok(policy)
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != 1 {
            bail!("MCP projection policy schema_version must be 1");
        }
        if self.exports.is_empty() {
            bail!("MCP projection policy authorizes no exports");
        }
        let mut seen = BTreeSet::new();
        for export in &self.exports {
            if export.interface.is_empty() || export.function.is_empty() {
                bail!("MCP export interface and function must be non-empty");
            }
            if export.effect != Effect::Read {
                bail!(
                    "MCP export {}.{} requests {:?}; this slice is read-only",
                    export.interface,
                    export.function,
                    export.effect
                );
            }
            match export.content {
                Content::Image | Content::Audio => {
                    let mime = export
                        .mime_type
                        .as_deref()
                        .context("image/audio export requires mime_type")?;
                    let expected = if export.content == Content::Image {
                        "image/"
                    } else {
                        "audio/"
                    };
                    if !mime.starts_with(expected) {
                        bail!("{mime:?} is not an {expected} MIME type");
                    }
                    if export.max_bytes == 0 {
                        bail!("image/audio export max_bytes must be greater than zero");
                    }
                }
                Content::ResourceLink | Content::Json => {}
            }
            if !seen.insert((export.interface.as_str(), export.function.as_str())) {
                bail!(
                    "duplicate MCP export {}.{}",
                    export.interface,
                    export.function
                );
            }
        }
        Ok(())
    }

    pub fn authorize(&self, principal: &str, desktop: &str) -> Result<()> {
        let desktops = self
            .principals
            .get(principal)
            .with_context(|| format!("principal {principal:?} is not authorized"))?;
        if !desktops.iter().any(|allowed| allowed == desktop) {
            bail!("principal {principal:?} is not authorized for Desktop {desktop:?}");
        }
        Ok(())
    }

    pub fn export(&self, interface: &str, function: &str) -> Option<&ExportPolicy> {
        self.exports
            .iter()
            .find(|export| export.interface == interface && export.function == function)
    }
}

/// One function read from the compiled component type and authorized by policy.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectedFunction {
    pub interface: String,
    pub function: String,
    pub params: Vec<ProjectedParam>,
    #[serde(skip)]
    pub result: Option<Type>,
    pub effect: Effect,
    pub content: Content,
    pub mime_type: Option<String>,
    pub max_bytes: usize,
    pub result_kind: String,
    pub tool: ProjectedTool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectedParam {
    pub name: String,
    #[serde(skip)]
    pub ty: Type,
    pub schema: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectedTool {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    #[serde(rename = "outputSchema")]
    pub output_schema: Value,
    pub annotations: Value,
    #[serde(skip_serializing)]
    pub schema_digest: String,
}

/// A component's decoded export surface plus operator policy.
pub struct Projection {
    resolve: Resolve,
    functions: Vec<ProjectedFunction>,
}

impl Projection {
    /// Decode the component's embedded WIT and apply policy. An export that is
    /// not named by the policy is omitted, not guessed at.
    pub fn build(bytes: &[u8], policy: &Policy) -> Result<Self> {
        policy.validate()?;
        let (resolve, world) = crate::spore::decoded_world(bytes)?;
        let mut found = BTreeMap::<(String, String), Function>::new();
        for (key, item) in &resolve.worlds[world].exports {
            let WorldItem::Interface { id, .. } = item else {
                continue;
            };
            let interface = resolve.name_world_key(key);
            for (name, function) in &resolve.interfaces[*id].functions {
                if function.kind == FunctionKind::Freestanding {
                    found.insert((interface.clone(), name.clone()), function.clone());
                }
            }
        }
        let mut functions = Vec::new();
        for export in &policy.exports {
            let function = found
                .get(&(export.interface.clone(), export.function.clone()))
                .with_context(|| {
                    format!(
                        "policy export {}.{} is not present in the component",
                        export.interface, export.function
                    )
                })?;
            let params = function
                .params
                .iter()
                .map(|param| {
                    Ok(ProjectedParam {
                        name: param.name.clone(),
                        ty: param.ty,
                        schema: schema_for(&resolve, param.ty, 0)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let tool_name = tool_name(&export.interface, &export.function);
            let input_schema = json!({
                "type": "object",
                "properties": params.iter().map(|param| (param.name.clone(), param.schema.clone())).collect::<serde_json::Map<_, _>>(),
                "required": params.iter().map(|param| param.name.clone()).collect::<Vec<_>>(),
                "additionalProperties": false,
            });
            let output_schema = json!({
                "type": "object",
                "properties": {
                    "value": function.result.map(|result| schema_for(&resolve, result, 0)).transpose()?.unwrap_or(Value::Null),
                },
                "required": ["value"],
                "additionalProperties": false,
            });
            let schema_digest = sha256_json(&json!({
                "interface": export.interface,
                "function": export.function,
                "input": input_schema,
                "output": output_schema,
            }));
            functions.push(ProjectedFunction {
                interface: export.interface.clone(),
                function: export.function.clone(),
                params,
                result: function.result,
                effect: export.effect,
                content: export.content,
                mime_type: export.mime_type.clone(),
                max_bytes: export.max_bytes,
                result_kind: function
                    .result
                    .map(|ty| wit_type_name(&resolve, ty))
                    .transpose()?
                    .unwrap_or_else(|| "none".to_string()),
                tool: ProjectedTool {
                    name: tool_name,
                    description: format!(
                        "Loam live image capability {}.{} projected from WIT. Effect: {:?}.",
                        export.interface, export.function, export.effect
                    ),
                    input_schema,
                    output_schema,
                    annotations: json!({
                        "readOnlyHint": true,
                        "destructiveHint": false,
                        "idempotentHint": true,
                        "openWorldHint": false,
                    }),
                    schema_digest,
                },
            });
        }
        let _ = world;
        Ok(Self { resolve, functions })
    }

    pub fn functions(&self) -> &[ProjectedFunction] {
        &self.functions
    }

    /// Raw discovery for a protocol-neutral host primitive. Every freestanding
    /// export is visible; caller policy is a Soil application concern, not this
    /// decoder. All values are typed JSON; no MCP content mapping is applied.
    pub fn build_all(bytes: &[u8]) -> Result<Self> {
        let (resolve, world) = crate::spore::decoded_world(bytes)?;
        let mut exports = Vec::new();
        for (key, item) in &resolve.worlds[world].exports {
            let WorldItem::Interface { id, .. } = item else {
                continue;
            };
            let interface = resolve.name_world_key(key);
            for (name, function) in &resolve.interfaces[*id].functions {
                if function.kind == FunctionKind::Freestanding {
                    exports.push(ExportPolicy {
                        interface: interface.clone(),
                        function: name.clone(),
                        effect: Effect::Read,
                        content: Content::Json,
                        mime_type: None,
                        max_bytes: default_max_bytes(),
                    });
                }
            }
        }
        let policy = Policy {
            schema_version: 1,
            principals: BTreeMap::new(),
            exports,
        };
        Self::build(bytes, &policy)
    }

    pub fn catalog(&self) -> Value {
        json!(
            self.functions
                .iter()
                .map(|function| {
                    let tool = function.tool.clone();
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "inputSchema": tool.input_schema,
                        "outputSchema": tool.output_schema,
                        "annotations": tool.annotations,
                    })
                })
                .collect::<Vec<_>>()
        )
    }

    pub fn catalog_digest(&self) -> String {
        sha256_json(&self.catalog())
    }

    pub fn function(&self, tool: &str) -> Option<&ProjectedFunction> {
        self.functions
            .iter()
            .find(|function| function.tool.name == tool)
    }

    pub fn invoke(
        &self,
        store: &mut wasmtime::Store<crate::host::WasiHost>,
        instance: &wasmtime::component::Instance,
        tool: &str,
        arguments: &Value,
        expected_generation: Option<u64>,
        generation: u64,
    ) -> Result<Invocation> {
        let function = self
            .function(tool)
            .with_context(|| format!("unknown projected tool {tool:?}"))?;
        if let Some(expected) = expected_generation
            && expected != generation
        {
            bail!("stale image generation: expected {expected}, current {generation}");
        }
        let object = arguments
            .as_object()
            .context("projected arguments must be a JSON object")?;
        let mut params = Vec::with_capacity(function.params.len());
        for param in &function.params {
            let value = object
                .get(&param.name)
                .with_context(|| format!("missing projected argument {:?}", param.name))?;
            params.push(json_to_val(&self.resolve, param.ty, value, 0)?);
        }
        let extra = object
            .keys()
            .filter(|key| !function.params.iter().any(|param| param.name == **key))
            .cloned()
            .collect::<Vec<_>>();
        if !extra.is_empty() {
            bail!("unknown projected arguments: {}", extra.join(", "));
        }
        let interface_index = instance
            .get_export_index(&mut *store, None, &function.interface)
            .with_context(|| {
                format!("component has no exported interface {}", function.interface)
            })?;
        let function_index = instance
            .get_export_index(&mut *store, Some(&interface_index), &function.function)
            .with_context(|| {
                format!(
                    "component has no function {}.{}",
                    function.interface, function.function
                )
            })?;
        let callable = instance
            .get_func(&mut *store, function_index)
            .with_context(|| {
                format!(
                    "{}.{} is not a lifted function",
                    function.interface, function.function
                )
            })?;
        let mut results = match function.result {
            Some(ty) => vec![zero_val(&self.resolve, ty, 0)?],
            None => Vec::new(),
        };
        store.set_epoch_deadline(1);
        crate::live_image::arm_deadline(store.engine());
        callable
            .call(&mut *store, &params, &mut results)
            .map_err(anyhow::Error::from)
            .with_context(|| format!("call {}.{}", function.interface, function.function))?;
        let value = function
            .result
            .map(|_| results.first().context("function returned no result"))
            .transpose()?
            .map(|value| val_to_json(&self.resolve, value, 0))
            .transpose()?
            .unwrap_or(Value::Null);
        Ok(Invocation {
            tool: function.tool.name.clone(),
            interface: function.interface.clone(),
            function: function.function.clone(),
            content: function.content,
            mime_type: function.mime_type.clone(),
            max_bytes: function.max_bytes,
            result_kind: function.result_kind.clone(),
            value,
        })
    }

    /// Render the declared return value as the requested MCP content. Byte
    /// bounds and MIME/type agreement are checked before the result is exposed.
    pub fn render(&self, invocation: &Invocation) -> Result<Value> {
        match invocation.content {
            Content::Json => Ok(json!({
                "content": [{
                    "type": "text",
                    "text": serde_json::to_string(&invocation.value)?,
                }],
                "structuredContent": {"value": invocation.value},
            })),
            Content::Image | Content::Audio => {
                let bytes = bytes_from_json(&invocation.value)
                    .context("image/audio export did not return list<u8>")?;
                if bytes.len() > invocation.max_bytes {
                    bail!(
                        "projected content is {} bytes, over the {} byte bound",
                        bytes.len(),
                        invocation.max_bytes
                    );
                }
                let mime = invocation
                    .mime_type
                    .as_deref()
                    .context("image/audio export has no MIME policy")?;
                let kind = if invocation.content == Content::Image {
                    "image"
                } else {
                    "audio"
                };
                Ok(json!({
                    "content": [{
                        "type": kind,
                        "data": base64_encode(&bytes),
                        "mimeType": mime,
                    }],
                    "structuredContent": {
                        "value": invocation.value,
                    },
                    "_meta": {
                        "content_type": mime,
                        "byte_length": bytes.len(),
                    },
                }))
            }
            Content::ResourceLink => {
                let uri = invocation
                    .value
                    .as_str()
                    .context("resource-link export did not return a string URI")?;
                if uri.trim().is_empty() || uri.contains('\n') || uri.contains('\r') {
                    bail!("resource-link URI is empty or contains a newline");
                }
                if !(uri.starts_with("vfs://")
                    || uri.starts_with("https://")
                    || uri.starts_with("http://"))
                {
                    bail!("resource-link URI must be vfs://, http:// or https://");
                }
                Ok(json!({
                    "content": [{
                        "type": "resource_link",
                        "uri": uri,
                        "name": invocation.function,
                    }],
                    "structuredContent": {"value": uri},
                }))
            }
        }
    }
}

pub struct Invocation {
    pub tool: String,
    pub interface: String,
    pub function: String,
    pub content: Content,
    pub mime_type: Option<String>,
    pub max_bytes: usize,
    pub result_kind: String,
    pub value: Value,
}

fn bytes_from_json(value: &Value) -> Result<Vec<u8>> {
    let values = value.as_array().context("expected a list<u8> array")?;
    values
        .iter()
        .map(|value| {
            let byte = value.as_u64().context("expected an unsigned byte")?;
            u8::try_from(byte).context("byte out of range")
        })
        .collect()
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn tool_name(interface: &str, function: &str) -> String {
    let mut name = format!("{interface}_{function}");
    name = name
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect();
    while name.contains("__") {
        name = name.replace("__", "_");
    }
    name.trim_matches('_').to_ascii_lowercase()
}

fn sha256_json(value: &Value) -> String {
    format!("sha256:{:x}", Sha256::digest(value.to_string().as_bytes()))
}

fn wit_type_name(resolve: &Resolve, ty: Type) -> Result<String> {
    Ok(match ty {
        Type::Bool => "bool".into(),
        Type::U8 => "u8".into(),
        Type::U16 => "u16".into(),
        Type::U32 => "u32".into(),
        Type::U64 => "u64".into(),
        Type::S8 => "s8".into(),
        Type::S16 => "s16".into(),
        Type::S32 => "s32".into(),
        Type::S64 => "s64".into(),
        Type::F32 => "f32".into(),
        Type::F64 => "f64".into(),
        Type::Char => "char".into(),
        Type::String => "string".into(),
        Type::Id(id) => match &resolve.types[id].kind {
            TypeDefKind::Type(ty) => wit_type_name(resolve, *ty)?,
            TypeDefKind::List(Type::U8) => "list<u8>".into(),
            TypeDefKind::List(ty) => format!("list<{}>", wit_type_name(resolve, *ty)?),
            TypeDefKind::Option(ty) => format!("option<{}>", wit_type_name(resolve, *ty)?),
            TypeDefKind::Result(result) => {
                let ok = result
                    .ok
                    .map(|ty| wit_type_name(resolve, ty))
                    .transpose()?
                    .unwrap_or_else(|| "none".into());
                let err = result
                    .err
                    .map(|ty| wit_type_name(resolve, ty))
                    .transpose()?
                    .unwrap_or_else(|| "none".into());
                format!("result<{ok},{err}>")
            }
            TypeDefKind::Record(record) => format!(
                "record<{}>",
                record
                    .fields
                    .iter()
                    .map(|field| field.name.clone())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            TypeDefKind::Tuple(tuple) => format!(
                "tuple<{}>",
                tuple
                    .types
                    .iter()
                    .map(|ty| wit_type_name(resolve, *ty))
                    .collect::<Result<Vec<_>>>()?
                    .join(",")
            ),
            TypeDefKind::Variant(_) => "variant".into(),
            TypeDefKind::Enum(_) => "enum".into(),
            TypeDefKind::Flags(_) => "flags".into(),
            TypeDefKind::FixedLengthList(ty, len) => {
                format!("list<{}>;{len}", wit_type_name(resolve, *ty)?)
            }
            TypeDefKind::Map(key, value) => format!(
                "map<{},{}>",
                wit_type_name(resolve, *key)?,
                wit_type_name(resolve, *value)?
            ),
            TypeDefKind::Resource
            | TypeDefKind::Handle(_)
            | TypeDefKind::Future(_)
            | TypeDefKind::Stream(_)
            | TypeDefKind::Unknown => {
                bail!("WIT type is not projectable in this slice")
            }
        },
        Type::ErrorContext => bail!("WIT error-context is not projectable"),
    })
}

fn schema_for(resolve: &Resolve, ty: Type, depth: usize) -> Result<Value> {
    if depth > 32 {
        bail!("WIT type nesting exceeds 32 levels");
    }
    Ok(match ty {
        Type::Bool => json!({"type": "boolean"}),
        Type::U8 => json!({"type": "integer", "minimum": 0, "maximum": u8::MAX}),
        Type::U16 => json!({"type": "integer", "minimum": 0, "maximum": u16::MAX}),
        Type::U32 => json!({"type": "integer", "minimum": 0, "maximum": u32::MAX}),
        Type::U64 => json!({"type": "integer", "minimum": 0}),
        Type::S8 => json!({"type": "integer", "minimum": i8::MIN, "maximum": i8::MAX}),
        Type::S16 => json!({"type": "integer", "minimum": i16::MIN, "maximum": i16::MAX}),
        Type::S32 => json!({"type": "integer", "minimum": i32::MIN, "maximum": i32::MAX}),
        Type::S64 => json!({"type": "integer", "minimum": i64::MIN, "maximum": i64::MAX}),
        Type::F32 | Type::F64 => json!({"type": "number"}),
        Type::Char => json!({"type": "string", "minLength": 1, "maxLength": 1}),
        Type::String => json!({"type": "string"}),
        Type::Id(id) => schema_for_type_id(resolve, id, depth + 1)?,
        Type::ErrorContext => bail!("WIT error-context is not projectable in this slice"),
    })
}

fn schema_for_type_id(resolve: &Resolve, id: TypeId, depth: usize) -> Result<Value> {
    let kind = &resolve.types[id].kind;
    Ok(match kind {
        TypeDefKind::Type(ty) => schema_for(resolve, *ty, depth + 1)?,
        TypeDefKind::Record(record) => {
            let properties = record
                .fields
                .iter()
                .map(|field| {
                    Ok((
                        field.name.clone(),
                        schema_for(resolve, field.ty, depth + 1)?,
                    ))
                })
                .collect::<Result<serde_json::Map<_, _>>>()?;
            json!({
                "type": "object",
                "properties": properties,
                "required": record.fields.iter().map(|field| field.name.clone()).collect::<Vec<_>>(),
                "additionalProperties": false,
            })
        }
        TypeDefKind::Tuple(tuple) => json!({
            "type": "array",
            "prefixItems": tuple.types.iter().map(|ty| schema_for(resolve, *ty, depth + 1)).collect::<Result<Vec<_>>>()?,
            "minItems": tuple.types.len(),
            "maxItems": tuple.types.len(),
        }),
        TypeDefKind::Variant(variant) => {
            let cases = variant
                .cases
                .iter()
                .map(|case| -> Result<Value> {
                    let mut properties = serde_json::Map::new();
                    properties.insert("case".into(), json!({"const": case.name}));
                    if let Some(ty) = case.ty {
                        properties.insert("value".into(), schema_for(resolve, ty, depth + 1)?);
                    }
                    Ok(json!({
                        "type": "object",
                        "properties": properties,
                        "required": ["case"],
                        "additionalProperties": false,
                    }))
                })
                .collect::<Result<Vec<_>>>()?;
            json!({"oneOf": cases})
        }
        TypeDefKind::Enum(enumeration) => json!({
            "type": "string",
            "enum": enumeration.cases.iter().map(|case| case.name.clone()).collect::<Vec<_>>(),
        }),
        TypeDefKind::Flags(flags) => json!({
            "type": "array",
            "items": {"type": "string", "enum": flags.flags.iter().map(|flag| flag.name.clone()).collect::<Vec<_>>()},
            "uniqueItems": true,
        }),
        TypeDefKind::Option(ty) => {
            json!({"anyOf": [schema_for(resolve, *ty, depth + 1)?, {"type": "null"}]})
        }
        TypeDefKind::Result(result) => {
            let ok = result
                .ok
                .map(|ty| schema_for(resolve, ty, depth + 1))
                .transpose()?
                .unwrap_or(Value::Null);
            let err = result
                .err
                .map(|ty| schema_for(resolve, ty, depth + 1))
                .transpose()?
                .unwrap_or(Value::Null);
            json!({"oneOf": [
                {"type": "object", "properties": {"ok": {"const": true}, "value": ok}, "required": ["ok"], "additionalProperties": false},
                {"type": "object", "properties": {"ok": {"const": false}, "error": err}, "required": ["ok"], "additionalProperties": false}
            ]})
        }
        TypeDefKind::List(ty) => {
            json!({"type": "array", "items": schema_for(resolve, *ty, depth + 1)?})
        }
        TypeDefKind::FixedLengthList(ty, len) => json!({
            "type": "array",
            "items": schema_for(resolve, *ty, depth + 1)?,
            "minItems": len,
            "maxItems": len,
        }),
        TypeDefKind::Map(key, value) => json!({
            "type": "object",
            "additionalProperties": schema_for(resolve, *value, depth + 1)?,
            "propertyNames": {"type": "string"},
            "x-wit-key": schema_for(resolve, *key, depth + 1)?,
        }),
        TypeDefKind::Resource
        | TypeDefKind::Handle(Handle::Own(_))
        | TypeDefKind::Handle(Handle::Borrow(_))
        | TypeDefKind::Future(_)
        | TypeDefKind::Stream(_)
        | TypeDefKind::Unknown => bail!(
            "WIT type {} is not projectable in this read-only slice",
            resolve.types[id].name.as_deref().unwrap_or("<anonymous>")
        ),
    })
}

fn json_to_val(
    resolve: &Resolve,
    ty: Type,
    value: &Value,
    depth: usize,
) -> Result<wasmtime::component::Val> {
    use wasmtime::component::Val;
    if depth > 32 {
        bail!("JSON value nesting exceeds 32 levels");
    }
    Ok(match ty {
        Type::Bool => Val::Bool(value.as_bool().context("expected boolean")?),
        Type::U8 => Val::U8(number(value, u8::MIN as i128, u8::MAX as i128)?.try_into()?),
        Type::U16 => Val::U16(number(value, u16::MIN as i128, u16::MAX as i128)?.try_into()?),
        Type::U32 => Val::U32(number(value, 0, u32::MAX as i128)?.try_into()?),
        Type::U64 => Val::U64(number(value, 0, u64::MAX as i128)?.try_into()?),
        Type::S8 => Val::S8(number(value, i8::MIN as i128, i8::MAX as i128)?.try_into()?),
        Type::S16 => Val::S16(number(value, i16::MIN as i128, i16::MAX as i128)?.try_into()?),
        Type::S32 => Val::S32(number(value, i32::MIN as i128, i32::MAX as i128)?.try_into()?),
        Type::S64 => Val::S64(number(value, i64::MIN as i128, i64::MAX as i128)?.try_into()?),
        Type::F32 => Val::Float32(value.as_f64().context("expected number")? as f32),
        Type::F64 => Val::Float64(value.as_f64().context("expected number")?),
        Type::Char => {
            let text = value.as_str().context("expected one-character string")?;
            let mut chars = text.chars();
            let ch = chars.next().context("expected one character")?;
            if chars.next().is_some() {
                bail!("expected one character");
            }
            Val::Char(ch)
        }
        Type::String => Val::String(value.as_str().context("expected string")?.to_string()),
        Type::Id(id) => json_to_type_id(resolve, id, value, depth + 1)?,
        Type::ErrorContext => bail!("WIT error-context is not projectable"),
    })
}

fn json_to_type_id(
    resolve: &Resolve,
    id: TypeId,
    value: &Value,
    depth: usize,
) -> Result<wasmtime::component::Val> {
    use wasmtime::component::Val;
    let kind = &resolve.types[id].kind;
    Ok(match kind {
        TypeDefKind::Type(ty) => json_to_val(resolve, *ty, value, depth + 1)?,
        TypeDefKind::Record(record) => {
            let object = value.as_object().context("expected record object")?;
            let mut fields = Vec::with_capacity(record.fields.len());
            for field in &record.fields {
                let value = object
                    .get(&field.name)
                    .with_context(|| format!("missing record field {:?}", field.name))?;
                fields.push((
                    field.name.clone(),
                    json_to_val(resolve, field.ty, value, depth + 1)?,
                ));
            }
            Val::Record(fields)
        }
        TypeDefKind::Tuple(tuple) => {
            let values = value.as_array().context("expected tuple array")?;
            if values.len() != tuple.types.len() {
                bail!("tuple expects {} items", tuple.types.len());
            }
            Val::Tuple(
                tuple
                    .types
                    .iter()
                    .zip(values)
                    .map(|(ty, value)| json_to_val(resolve, *ty, value, depth + 1))
                    .collect::<Result<Vec<_>>>()?,
            )
        }
        TypeDefKind::Variant(variant) => {
            let (case, payload) = if let Some(case) = value.as_str() {
                (case, None)
            } else {
                let object = value.as_object().context("expected variant object")?;
                (
                    object
                        .get("case")
                        .and_then(Value::as_str)
                        .context("variant needs case")?,
                    object.get("value"),
                )
            };
            let case = variant
                .cases
                .iter()
                .find(|candidate| candidate.name == case)
                .context("unknown variant case")?;
            let payload = match (case.ty, payload) {
                (Some(ty), Some(value)) => {
                    Some(Box::new(json_to_val(resolve, ty, value, depth + 1)?))
                }
                (None, None) => None,
                (Some(_), None) => bail!("variant case {:?} needs a value", case.name),
                (None, Some(_)) => bail!("variant case {:?} takes no value", case.name),
            };
            Val::Variant(case.name.clone(), payload)
        }
        TypeDefKind::Enum(enumeration) => {
            let case = value.as_str().context("expected enum string")?;
            if !enumeration
                .cases
                .iter()
                .any(|candidate| candidate.name == case)
            {
                bail!("unknown enum case {case:?}");
            }
            Val::Enum(case.to_string())
        }
        TypeDefKind::Flags(flags) => {
            let values = value.as_array().context("expected flags array")?;
            let mut names = Vec::with_capacity(values.len());
            for value in values {
                let name = value.as_str().context("flags must be strings")?;
                if !flags.flags.iter().any(|flag| flag.name == name) {
                    bail!("unknown flag {name:?}");
                }
                names.push(name.to_string());
            }
            Val::Flags(names)
        }
        TypeDefKind::Option(ty) => {
            if value.is_null() {
                Val::Option(None)
            } else {
                Val::Option(Some(Box::new(json_to_val(resolve, *ty, value, depth + 1)?)))
            }
        }
        TypeDefKind::Result(result) => {
            let object = value.as_object().context("expected result object")?;
            let ok = object
                .get("ok")
                .and_then(Value::as_bool)
                .context("result needs ok")?;
            if ok {
                let value = match result.ok {
                    Some(ty) => Some(Box::new(json_to_val(
                        resolve,
                        ty,
                        object.get("value").context("result ok needs value")?,
                        depth + 1,
                    )?)),
                    None => None,
                };
                Val::Result(Ok(value))
            } else {
                let value = match result.err {
                    Some(ty) => Some(Box::new(json_to_val(
                        resolve,
                        ty,
                        object.get("error").context("result error needs error")?,
                        depth + 1,
                    )?)),
                    None => None,
                };
                Val::Result(Err(value))
            }
        }
        TypeDefKind::List(ty) => {
            let values = value.as_array().context("expected list array")?;
            Val::List(
                values
                    .iter()
                    .map(|value| json_to_val(resolve, *ty, value, depth + 1))
                    .collect::<Result<Vec<_>>>()?,
            )
        }
        TypeDefKind::FixedLengthList(ty, len) => {
            let values = value.as_array().context("expected fixed list array")?;
            if values.len() != *len as usize {
                bail!("fixed-length list expects {len} items");
            }
            Val::List(
                values
                    .iter()
                    .map(|value| json_to_val(resolve, *ty, value, depth + 1))
                    .collect::<Result<Vec<_>>>()?,
            )
        }
        TypeDefKind::Map(key, value_ty) => {
            let object = value.as_object().context("expected map object")?;
            let mut entries = Vec::with_capacity(object.len());
            for (key_value, value) in object {
                entries.push((
                    json_to_val(resolve, *key, &Value::String(key_value.clone()), depth + 1)?,
                    json_to_val(resolve, *value_ty, value, depth + 1)?,
                ));
            }
            Val::Map(entries)
        }
        TypeDefKind::Resource
        | TypeDefKind::Handle(_)
        | TypeDefKind::Future(_)
        | TypeDefKind::Stream(_)
        | TypeDefKind::Unknown => bail!("WIT type is not projectable in this slice"),
    })
}

fn val_to_json(
    _resolve: &Resolve,
    value: &wasmtime::component::Val,
    depth: usize,
) -> Result<Value> {
    use wasmtime::component::Val;
    if depth > 32 {
        bail!("WIT result nesting exceeds 32 levels");
    }
    Ok(match value {
        Val::Bool(value) => json!(value),
        Val::U8(value) => json!(value),
        Val::U16(value) => json!(value),
        Val::U32(value) => json!(value),
        Val::U64(value) => json!(value),
        Val::S8(value) => json!(value),
        Val::S16(value) => json!(value),
        Val::S32(value) => json!(value),
        Val::S64(value) => json!(value),
        Val::Float32(value) => json!(value),
        Val::Float64(value) => json!(value),
        Val::Char(value) => json!(value.to_string()),
        Val::String(value) => json!(value),
        Val::List(values) | Val::FixedLengthList(values) => values
            .iter()
            .map(|value| val_to_json(_resolve, value, depth + 1))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array)?,
        Val::Record(fields) => Value::Object(
            fields
                .iter()
                .map(|(name, value)| Ok((name.clone(), val_to_json(_resolve, value, depth + 1)?)))
                .collect::<Result<serde_json::Map<_, _>>>()?,
        ),
        Val::Tuple(values) => values
            .iter()
            .map(|value| val_to_json(_resolve, value, depth + 1))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array)?,
        Val::Variant(case, payload) => {
            let mut object = serde_json::Map::new();
            object.insert("case".into(), json!(case));
            if let Some(payload) = payload {
                object.insert("value".into(), val_to_json(_resolve, payload, depth + 1)?);
            }
            Value::Object(object)
        }
        Val::Enum(case) => json!(case),
        Val::Flags(flags) => json!(flags),
        Val::Option(value) => match value {
            Some(value) => val_to_json(_resolve, value, depth + 1)?,
            None => Value::Null,
        },
        Val::Result(result) => match result {
            Ok(value) => {
                let mut object = serde_json::Map::new();
                object.insert("ok".into(), Value::Bool(true));
                if let Some(value) = value {
                    object.insert("value".into(), val_to_json(_resolve, value, depth + 1)?);
                }
                Value::Object(object)
            }
            Err(value) => {
                let mut object = serde_json::Map::new();
                object.insert("ok".into(), Value::Bool(false));
                if let Some(value) = value {
                    object.insert("error".into(), val_to_json(_resolve, value, depth + 1)?);
                }
                Value::Object(object)
            }
        },
        Val::Map(entries) => {
            let mut object = serde_json::Map::new();
            for (key, value) in entries {
                let key = val_to_json(_resolve, key, depth + 1)?;
                let key = key.as_str().context("map key is not a string")?;
                object.insert(key.to_string(), val_to_json(_resolve, value, depth + 1)?);
            }
            Value::Object(object)
        }
        Val::Resource(_) | Val::Future(_) | Val::Stream(_) | Val::ErrorContext(_) => {
            bail!("resource/future/stream results are not projectable in this slice")
        }
    })
}

fn zero_val(resolve: &Resolve, ty: Type, depth: usize) -> Result<wasmtime::component::Val> {
    use wasmtime::component::Val;
    if depth > 32 {
        bail!("WIT result type nesting exceeds 32 levels");
    }
    Ok(match ty {
        Type::Bool => Val::Bool(false),
        Type::U8 => Val::U8(0),
        Type::U16 => Val::U16(0),
        Type::U32 => Val::U32(0),
        Type::U64 => Val::U64(0),
        Type::S8 => Val::S8(0),
        Type::S16 => Val::S16(0),
        Type::S32 => Val::S32(0),
        Type::S64 => Val::S64(0),
        Type::F32 => Val::Float32(0.0),
        Type::F64 => Val::Float64(0.0),
        Type::Char => Val::Char('\0'),
        Type::String => Val::String(String::new()),
        Type::Id(id) => zero_type_id(resolve, id, depth + 1)?,
        Type::ErrorContext => bail!("WIT error-context is not projectable"),
    })
}

fn zero_type_id(resolve: &Resolve, id: TypeId, depth: usize) -> Result<wasmtime::component::Val> {
    use wasmtime::component::Val;
    let kind = &resolve.types[id].kind;
    Ok(match kind {
        TypeDefKind::Type(ty) => zero_val(resolve, *ty, depth + 1)?,
        TypeDefKind::Record(record) => Val::Record(
            record
                .fields
                .iter()
                .map(|field| Ok((field.name.clone(), zero_val(resolve, field.ty, depth + 1)?)))
                .collect::<Result<Vec<_>>>()?,
        ),
        TypeDefKind::Tuple(tuple) => Val::Tuple(
            tuple
                .types
                .iter()
                .map(|ty| zero_val(resolve, *ty, depth + 1))
                .collect::<Result<Vec<_>>>()?,
        ),
        TypeDefKind::Variant(variant) => {
            let case = variant.cases.first().context("empty variant")?;
            Val::Variant(
                case.name.clone(),
                case.ty
                    .map(|ty| zero_val(resolve, ty, depth + 1).map(Box::new))
                    .transpose()?,
            )
        }
        TypeDefKind::Enum(enumeration) => Val::Enum(
            enumeration
                .cases
                .first()
                .context("empty enum")?
                .name
                .clone(),
        ),
        TypeDefKind::Flags(_) => Val::Flags(Vec::new()),
        TypeDefKind::Option(_) => Val::Option(None),
        TypeDefKind::Result(result) => {
            let value = result
                .err
                .map(|ty| zero_val(resolve, ty, depth + 1).map(Box::new))
                .transpose()?;
            Val::Result(Err(value))
        }
        TypeDefKind::List(_) => Val::List(Vec::new()),
        TypeDefKind::FixedLengthList(ty, len) => Val::List(
            (0..*len)
                .map(|_| zero_val(resolve, *ty, depth + 1))
                .collect::<Result<Vec<_>>>()?,
        ),
        TypeDefKind::Map(_, _) => Val::Map(Vec::new()),
        TypeDefKind::Resource
        | TypeDefKind::Handle(_)
        | TypeDefKind::Future(_)
        | TypeDefKind::Stream(_)
        | TypeDefKind::Unknown => bail!("WIT type is not projectable in this slice"),
    })
}

fn number(value: &Value, min: i128, max: i128) -> Result<i128> {
    let number = value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
        .context("expected integer")? as i128;
    if number < min || number > max {
        bail!("integer {number} is outside [{min}, {max}]");
    }
    Ok(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_are_stable_and_safe() {
        assert_eq!(
            tool_name("test:projection/api@0.1.0", "record-count"),
            "test_projection_api_0_1_0_record_count"
        );
    }

    #[test]
    fn writes_are_refused() {
        let policy = Policy {
            schema_version: 1,
            principals: BTreeMap::new(),
            exports: vec![ExportPolicy {
                interface: "test:projection/api@0.1.0".into(),
                function: "write".into(),
                effect: Effect::Mutating,
                content: Content::Json,
                mime_type: None,
                max_bytes: 1,
            }],
        };
        assert!(policy.validate().is_err());
    }
}
