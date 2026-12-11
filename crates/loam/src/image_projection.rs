//! Protocol-neutral host primitive for a Soil application that projects
//! another live image's exported WIT functions.
//!
//! This is the only Rust-side MCP-adjacent surface: it exposes raw typed WIT
//! metadata and values. Catalog names, MCP schemas, policy filtering, JSON-RPC
//! and rich content composition belong to the Soil Spore using it.

use anyhow::Result;
use wasmtime::component::{HasSelf, Linker};

use crate::{
    host::WasiHost,
    mcp_projection::{Invocation, ProjectedFunction},
};

wasmtime::component::bindgen!({
    path: "../../wit/loam-image-project.wit",
    world: "projection-host",
});

pub use self::loam::image_project::types::{Capability, Content, Error};

/// A host-owned target image plus the caller's authenticated context. The
/// caller never supplies an actor: the host derives it from the live image.
pub trait ImageProjection: Send + Sync {
    fn catalog(&self) -> Result<Vec<ProjectedFunction>>;
    fn call(&self, tool: &str, arguments: &str) -> Result<Invocation>;
}

pub fn add_to_linker<T>(linker: &mut Linker<T>) -> Result<()>
where
    T: self::loam::image_project::projection::Host + 'static,
{
    self::loam::image_project::projection::add_to_linker::<T, HasSelf<T>>(linker, |state| state)?;
    Ok(())
}

impl self::loam::image_project::projection::Host for WasiHost {
    fn catalog(&mut self) -> std::result::Result<Vec<Capability>, Error> {
        let Some(target) = self.image_projection.as_ref() else {
            return Err(Error::Unavailable);
        };
        let functions = target.catalog().map_err(map_error)?;
        Ok(functions
            .into_iter()
            .map(|function| Capability {
                interface_name: function.interface,
                function: function.function,
                input_schema: function.tool.input_schema.to_string(),
                output_schema: function.tool.output_schema.to_string(),
                result_kind: function.result_kind,
            })
            .collect())
    }

    fn call(&mut self, tool: String, arguments: String) -> std::result::Result<Content, Error> {
        let Some(target) = self.image_projection.as_ref() else {
            return Err(Error::Unavailable);
        };
        let invocation = target.call(&tool, &arguments).map_err(map_error)?;
        let json = serde_json::to_string(&invocation.value).map_err(|_| Error::Invalid)?;
        let bytes = if invocation.result_kind == "list<u8>" {
            invocation.value.as_array().and_then(|values| {
                values
                    .iter()
                    .map(|value| value.as_u64().and_then(|byte| u8::try_from(byte).ok()))
                    .collect::<Option<Vec<u8>>>()
            })
        } else {
            None
        };
        let uri = if invocation.result_kind == "string" {
            invocation.value.as_str().map(str::to_string)
        } else {
            None
        };
        let byte_length = bytes.as_ref().map_or(0, |bytes| bytes.len() as u64);
        let data_base64 = bytes.as_ref().map(|bytes| {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(bytes)
        });
        Ok(Content {
            result_kind: invocation.result_kind,
            json,
            bytes,
            data_base64,
            uri,
            byte_length,
        })
    }
}

fn map_error(error: anyhow::Error) -> Error {
    let message = error.to_string().to_ascii_lowercase();
    if message.contains("not authorized") || message.contains("denied") {
        Error::Denied
    } else if message.contains("unknown projected tool") || message.contains("not present") {
        Error::NotFound
    } else if message.contains("over the") && message.contains("bound") {
        Error::OverBudget
    } else if message.contains("not available") || message.contains("unavailable") {
        Error::Unavailable
    } else {
        Error::Invalid
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_projection::Projection;
    use crate::policy::WasiHostPolicy;
    use std::sync::Arc;

    struct Fake {
        functions: Vec<ProjectedFunction>,
    }

    impl ImageProjection for Fake {
        fn catalog(&self) -> Result<Vec<ProjectedFunction>> {
            Ok(self.functions.clone())
        }

        fn call(&self, tool: &str, _arguments: &str) -> Result<Invocation> {
            if tool != "test_projection_api_0_1_0_count" {
                anyhow::bail!("unknown projected tool");
            }
            Ok(Invocation {
                tool: tool.to_string(),
                interface: "test:projection/api@0.1.0".into(),
                function: "count".into(),
                content: crate::mcp_projection::Content::Json,
                mime_type: None,
                max_bytes: 64,
                result_kind: "u32".into(),
                value: serde_json::json!(7),
            })
        }
    }

    #[test]
    fn host_primitive_exposes_raw_catalog_and_typed_call() {
        let bytes = wat::parse_str(include_str!("../fixtures/projection/module.wat")).unwrap();
        let functions = Projection::build_all(&bytes).unwrap().functions().to_vec();
        let fake = Arc::new(Fake { functions });
        let mut host = crate::host::WasiHostBuilder::new(WasiHostPolicy::default())
            .image_projection(fake)
            .build()
            .unwrap();
        let catalog =
            <WasiHost as self::loam::image_project::projection::Host>::catalog(&mut host).unwrap();
        assert_eq!(catalog.len(), 5);
        assert!(catalog.iter().any(|item| item.function == "count"));
        let content = <WasiHost as self::loam::image_project::projection::Host>::call(
            &mut host,
            "test_projection_api_0_1_0_count".into(),
            "{}".into(),
        )
        .unwrap();
        assert_eq!(content.result_kind, "u32");
        assert_eq!(content.json, "7");
    }

    #[test]
    fn error_mapping_is_typed() {
        assert_eq!(
            map_error(anyhow::anyhow!(
                "image invocation is not authorized for actor"
            )),
            Error::Denied
        );
        assert_eq!(
            map_error(anyhow::anyhow!("unknown projected tool")),
            Error::NotFound
        );
        assert_eq!(
            map_error(anyhow::anyhow!(
                "projected content is over the 4 byte bound"
            )),
            Error::OverBudget
        );
    }
}
