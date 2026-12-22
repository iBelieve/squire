//! What a composed component's imports are for: `wac-graph` leaves out
//! the external ID of each import it leaves open (`(external-id
//! "virtio:rng")`), without which the kernel gives a driver no device.
//! [`keep`] puts them back.

use std::collections::HashMap;

use wasm_encoder::reencode::{ReencodeComponent, RoundtripReencoder};
use wasm_encoder::{Component, ComponentExternName, ComponentImportSection, RawSection};
use wasmparser::{BinaryReaderError, Chunk, Parser, Payload};

/// The ID of an import that a component can do without
/// (`squire_runtime::OPTIONAL`).
const OPTIONAL: &str = "optional";

/// The external ID of each of a component's imports, by the import's name.
pub type Ids = HashMap<String, Option<String>>;

/// The IDs of the imports of `component`.
pub fn of(component: &[u8]) -> Result<Ids, String> {
    let mut ids = Ids::new();
    for payload in top_level(component).map_err(|e| e.to_string())? {
        if let Payload::ComponentImportSection(imports) = payload {
            for import in imports {
                let name = import.map_err(|e| e.to_string())?.name;
                ids.insert(name.name.into(), name.external_id.map(Into::into));
            }
        }
    }
    Ok(ids)
}

/// `composed` with the ID that each of its imports has in `parts`, the
/// components it is made of. Where parts share an import, they have to
/// agree on what it is for. If only some can do without it, the whole needs
/// it.
pub fn keep(composed: &[u8], parts: &[Ids]) -> Result<Vec<u8>, String> {
    let mut out = Component::new();
    for payload in top_level(composed).map_err(|e| e.to_string())? {
        if let Payload::ComponentImportSection(imports) = payload {
            let mut section = ComponentImportSection::new();
            for import in imports {
                let import = import.map_err(|e| e.to_string())?;
                let name = import.name.name;
                let ids = parts.iter().filter_map(|ids| ids.get(name));
                let optional = ids.clone().all(|id| id.as_deref() == Some(OPTIONAL));
                let mut ids = ids.map(|id| id.clone().filter(|id| optional || id != OPTIONAL));
                let id = ids.next().flatten();
                if let Some(other) = ids.find(|other| *other != id) {
                    let what =
                        |id: &Option<String>| id.clone().unwrap_or_else(|| "nothing in particular".into());
                    return Err(format!(
                        "two of the components import {name}, one for {} and one for {}",
                        what(&id),
                        what(&other)
                    ));
                }
                let mut name = ComponentExternName::from(import.name);
                name.external_id = id.map(Into::into);
                let ty = RoundtripReencoder
                    .component_type_ref(import.ty)
                    .map_err(|e| e.to_string())?;
                section.import(name, ty);
            }
            out.section(&section);
        } else if let Some((id, range)) = payload.as_section() {
            out.section(&RawSection {
                id,
                data: &composed[range.start as usize..range.end as usize],
            });
        }
    }
    Ok(out.finish())
}

/// The payloads of `component` itself, not those of what is nested in it.
fn top_level(component: &[u8]) -> Result<Vec<Payload<'_>>, BinaryReaderError> {
    let mut payloads = Vec::new();
    let mut parser = Parser::new(0);
    let mut offset = 0;
    loop {
        let Chunk::Parsed { consumed, payload } = parser.parse(&component[offset..], true)? else {
            unreachable!("the parser has all the data there is");
        };
        offset += consumed;
        // The parser skips nested modules and components itself; the data
        // has to follow.
        if let Payload::ModuleSection { unchecked_range, .. }
        | Payload::ComponentSection { unchecked_range, .. } = &payload
        {
            offset = unchecked_range.end as usize;
        }
        let end = matches!(payload, Payload::End(_));
        payloads.push(payload);
        if end {
            return Ok(payloads);
        }
    }
}
