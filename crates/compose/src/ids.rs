//! What a composed component's imports are for: `wac-graph` leaves out
//! the external ID of each import it leaves open (`(external-id
//! "virtio:rng")`), without which the kernel gives a driver no device, and
//! which of them it can do without. [`keep`] puts both back.

use std::collections::HashMap;

use wasm_encoder::reencode::{ReencodeComponent, RoundtripReencoder};
use wasm_encoder::{Component, ComponentExternName, ComponentImportSection, RawSection};
use wasmparser::{BinaryReaderError, Chunk, Parser, Payload};

/// What a component says of its imports.
pub struct Imports {
    /// The external ID of each, by the import's name.
    pub ids: HashMap<String, Option<String>>,
    /// The names of those it can do without.
    pub optional: Vec<String>,
}

/// What `component` says of its imports.
pub fn of(component: &[u8]) -> Result<Imports, String> {
    let mut ids = HashMap::new();
    for payload in top_level(component).map_err(|e| e.to_string())? {
        if let Payload::ComponentImportSection(imports) = payload {
            for import in imports {
                let name = import.map_err(|e| e.to_string())?.name;
                ids.insert(name.name.into(), name.external_id.map(Into::into));
            }
        }
    }
    Ok(Imports {
        ids,
        optional: squire_optional::read(component)?,
    })
}

/// `composed` with the ID that each of its imports has in `parts`, the
/// components it is made of. Where parts share an import, they have to
/// agree on what it is for. If only some can do without it, the whole needs
/// it.
pub fn keep(composed: &[u8], parts: &[Imports]) -> Result<Vec<u8>, String> {
    let mut out = Component::new();
    let mut optional = Vec::new();
    for payload in top_level(composed).map_err(|e| e.to_string())? {
        if let Payload::ComponentImportSection(imports) = payload {
            let mut section = ComponentImportSection::new();
            for import in imports {
                let import = import.map_err(|e| e.to_string())?;
                let name = import.name.name;
                let mut users = parts.iter().filter(|part| part.ids.contains_key(name));
                if users.clone().all(|part| part.optional.iter().any(|o| o == name)) {
                    optional.push(name);
                }
                let id = users.next().and_then(|part| part.ids[name].clone());
                if let Some(other) = users.map(|part| &part.ids[name]).find(|other| **other != id) {
                    let what =
                        |id: &Option<String>| id.clone().unwrap_or_else(|| "nothing in particular".into());
                    return Err(format!(
                        "two of the components import {name}, one for {} and one for {}",
                        what(&id),
                        what(other)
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
    let mut out = out.finish();
    squire_optional::add(&mut out, optional);
    Ok(out)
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
