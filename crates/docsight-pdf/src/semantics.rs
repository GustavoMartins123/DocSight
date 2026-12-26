use crate::filters::decode_stream;
use crate::syntax::{ObjectRef, Value, malformed};
use crate::{
    ObjectStore, PageRecord, decode_pdf_string_exact, decode_pdf_text_string, destination_name,
    parse_box,
};
use docsight_core::{
    AttachmentRecord, DocsightError, FormField, FormFieldKind, Origin, OutlineItem, PageLabelEntry,
    Rect, StructureNode, format_ooxml_number,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const MAX_OUTLINE_DEPTH: usize = 64;
const MAX_OUTLINE_NODES: usize = 10_000;
const MAX_TREE_DEPTH: usize = 64;
const MAX_TREE_ENTRIES: usize = 50_000;
const MAX_TREE_NODES: usize = 50_000;
const MAX_STRUCT_DEPTH: usize = 64;
const MAX_STRUCT_NODES: usize = 50_000;
const MAX_FORM_DEPTH: usize = 64;
const MAX_FORM_FIELDS: usize = 10_000;
const MAX_FORM_NODES: usize = 50_000;
const MAX_ROLE_MAP_DEPTH: usize = 32;

const LOWER_HEX: &[u8; 16] = b"0123456789abcdef";

pub(crate) fn parse_named_destinations(
    store: &ObjectStore<'_>,
    catalog: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Value>, DocsightError> {
    let mut dests = BTreeMap::new();
    if let Some(legacy_value) = catalog.get("Dests") {
        let legacy = match store.resolve(legacy_value)? {
            Value::Dict(dict) => dict,
            Value::Null => BTreeMap::new(),
            _ => return Err(malformed("Catalog Dests must be a dictionary")),
        };
        for (name, value) in legacy {
            dests.insert(name, value);
        }
    }
    if let Some(names_value) = catalog.get("Names") {
        let names = match store.resolve(names_value)? {
            Value::Dict(dict) => dict,
            Value::Null => BTreeMap::new(),
            _ => return Err(malformed("Catalog Names must be a dictionary")),
        };
        if let Some(dests_tree) = names.get("Dests") {
            let mut entries = Vec::new();
            let mut active = BTreeSet::new();
            let mut node_count = 0_usize;
            collect_name_tree(
                store,
                dests_tree,
                0,
                &mut active,
                &mut node_count,
                &mut entries,
            )?;
            for (name, value) in entries {
                dests.insert(name, value);
            }
        }
    }
    Ok(dests)
}

pub(crate) fn parse_outlines(
    store: &ObjectStore<'_>,
    catalog: &BTreeMap<String, Value>,
    page_ref_to_number: &BTreeMap<ObjectRef, u32>,
    named_dests: &BTreeMap<String, Value>,
) -> Result<Vec<OutlineItem>, DocsightError> {
    let Some(outlines_value) = catalog.get("Outlines") else {
        return Ok(Vec::new());
    };
    let root_ref = match outlines_value {
        Value::Ref(reference) => Some(*reference),
        Value::Null => return Ok(Vec::new()),
        _ => None,
    };
    let root_dict = match store.resolve(outlines_value)? {
        Value::Dict(dict) => dict,
        Value::Null => return Ok(Vec::new()),
        _ => return Err(malformed("Catalog Outlines must be a dictionary")),
    };
    let Some(first) = root_dict.get("First") else {
        return Ok(Vec::new());
    };
    if matches!(first, Value::Null) {
        return Ok(Vec::new());
    }
    let mut visited = BTreeSet::new();
    if let Some(reference) = root_ref {
        visited.insert(reference);
    }
    let mut node_count = 0_usize;
    parse_outline_siblings(
        store,
        first,
        0,
        page_ref_to_number,
        named_dests,
        &mut visited,
        &mut node_count,
    )
}

fn parse_outline_siblings(
    store: &ObjectStore<'_>,
    first: &Value,
    level: u32,
    page_ref_to_number: &BTreeMap<ObjectRef, u32>,
    named_dests: &BTreeMap<String, Value>,
    visited: &mut BTreeSet<ObjectRef>,
    node_count: &mut usize,
) -> Result<Vec<OutlineItem>, DocsightError> {
    if level as usize > MAX_OUTLINE_DEPTH {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF outline depth".to_owned(),
            limit: MAX_OUTLINE_DEPTH as u64,
        });
    }
    let mut items = Vec::new();
    let mut current = Some(first.clone());
    while let Some(node_value) = current {
        if matches!(node_value, Value::Null) {
            break;
        }
        let reference = match node_value {
            Value::Ref(reference) => Some(reference),
            _ => None,
        };
        if let Some(reference) = reference
            && !visited.insert(reference)
        {
            return Err(malformed("cycle detected in PDF outlines"));
        }
        *node_count = node_count.saturating_add(1);
        if *node_count > MAX_OUTLINE_NODES {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF outline nodes".to_owned(),
                limit: MAX_OUTLINE_NODES as u64,
            });
        }
        let dict = match store.resolve(&node_value)? {
            Value::Dict(dict) => dict,
            _ => return Err(malformed("PDF outline item must be a dictionary")),
        };
        let title = match dict.get("Title") {
            Some(value) => match store.resolve(value)? {
                Value::String(bytes) => decode_pdf_text_string(&bytes).unwrap_or_default(),
                _ => return Err(malformed("PDF outline item Title must be a string")),
            },
            None => return Err(malformed("PDF outline item has no Title")),
        };
        let (page, destination) =
            resolve_outline_destination(store, &dict, page_ref_to_number, named_dests)?;
        let children = match dict.get("First") {
            Some(child) if !matches!(child, Value::Null) => parse_outline_siblings(
                store,
                child,
                level
                    .checked_add(1)
                    .ok_or_else(|| DocsightError::ResourceLimit {
                        resource: "PDF outline depth".to_owned(),
                        limit: MAX_OUTLINE_DEPTH as u64,
                    })?,
                page_ref_to_number,
                named_dests,
                visited,
                node_count,
            )?,
            _ => Vec::new(),
        };
        items.push(OutlineItem {
            title,
            level,
            page,
            destination,
            children,
        });
        current = dict.get("Next").cloned();
    }
    Ok(items)
}

fn resolve_outline_destination(
    store: &ObjectStore<'_>,
    dict: &BTreeMap<String, Value>,
    page_ref_to_number: &BTreeMap<ObjectRef, u32>,
    named_dests: &BTreeMap<String, Value>,
) -> Result<(Option<u32>, Option<String>), DocsightError> {
    if let Some(dest) = dict.get("Dest") {
        return resolve_dest_value(store, dest, page_ref_to_number, named_dests);
    }
    if let Some(action_value) = dict.get("A") {
        let action = match store.resolve(action_value)? {
            Value::Dict(dict) => dict,
            Value::Null => return Ok((None, None)),
            _ => return Err(malformed("PDF outline action must be a dictionary")),
        };
        if matches!(action.get("S"), Some(Value::Name(name)) if name == "GoTo")
            && let Some(dest) = action.get("D")
        {
            return resolve_dest_value(store, dest, page_ref_to_number, named_dests);
        }
    }
    Ok((None, None))
}

fn resolve_dest_value(
    store: &ObjectStore<'_>,
    value: &Value,
    page_ref_to_number: &BTreeMap<ObjectRef, u32>,
    named_dests: &BTreeMap<String, Value>,
) -> Result<(Option<u32>, Option<String>), DocsightError> {
    let resolved = store.resolve(value)?;
    match resolved {
        Value::Null => Ok((None, None)),
        Value::Array(values) => Ok((
            destination_page(store, &values, page_ref_to_number),
            destination_name(&Value::Array(values)),
        )),
        Value::Name(name) => {
            let page = named_dests
                .get(&name)
                .map(|target| resolve_named_dest_page(store, target, page_ref_to_number))
                .transpose()?
                .flatten();
            Ok((page, Some(name)))
        }
        Value::String(bytes) => {
            let name = decode_pdf_text_string(&bytes);
            let page = name
                .as_deref()
                .and_then(|key| named_dests.get(key))
                .map(|target| resolve_named_dest_page(store, target, page_ref_to_number))
                .transpose()?
                .flatten();
            Ok((page, name))
        }
        _ => Err(malformed("PDF outline destination has invalid type")),
    }
}

fn resolve_named_dest_page(
    store: &ObjectStore<'_>,
    value: &Value,
    page_ref_to_number: &BTreeMap<ObjectRef, u32>,
) -> Result<Option<u32>, DocsightError> {
    match store.resolve(value)? {
        Value::Array(values) => Ok(destination_page(store, &values, page_ref_to_number)),
        Value::Dict(dict) => match dict.get("D") {
            Some(dest) => match store.resolve(dest)? {
                Value::Array(values) => Ok(destination_page(store, &values, page_ref_to_number)),
                _ => Ok(None),
            },
            None => Ok(None),
        },
        _ => Ok(None),
    }
}

fn destination_page(
    store: &ObjectStore<'_>,
    values: &[Value],
    page_ref_to_number: &BTreeMap<ObjectRef, u32>,
) -> Option<u32> {
    match values.first()? {
        Value::Ref(reference) => page_ref_to_number.get(reference).copied(),
        Value::Int(index) if *index >= 0 => u32::try_from(*index)
            .ok()
            .and_then(|idx| idx.checked_add(1)),
        other => match store.resolve(other).ok()? {
            Value::Int(index) if index >= 0 => {
                u32::try_from(index).ok().and_then(|idx| idx.checked_add(1))
            }
            _ => None,
        },
    }
}

pub(crate) fn parse_page_labels(
    store: &ObjectStore<'_>,
    catalog: &BTreeMap<String, Value>,
    page_count: u32,
) -> Result<Vec<PageLabelEntry>, DocsightError> {
    let Some(labels_value) = catalog.get("PageLabels") else {
        return Ok(Vec::new());
    };
    if matches!(labels_value, Value::Null) {
        return Ok(Vec::new());
    }
    let mut ranges: BTreeMap<u32, Value> = BTreeMap::new();
    let mut active = BTreeSet::new();
    let mut entry_count = 0_usize;
    let mut node_count = 0_usize;
    collect_number_tree(
        store,
        labels_value,
        0,
        &mut active,
        &mut node_count,
        &mut ranges,
        &mut entry_count,
    )?;
    if ranges.is_empty() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::with_capacity(page_count as usize);
    for physical_index in 0..page_count {
        let label = match ranges.range(..=physical_index).next_back() {
            None => physical_index
                .checked_add(1)
                .ok_or_else(|| malformed("PDF page label index overflow"))?
                .to_string(),
            Some((&start_index, spec_value)) => {
                let spec = match store.resolve(spec_value)? {
                    Value::Dict(dict) => dict,
                    _ => return Err(malformed("PDF page label entry must be a dictionary")),
                };
                format_page_label(store, &spec, physical_index - start_index)?
            }
        };
        entries.push(PageLabelEntry {
            page: physical_index + 1,
            label,
        });
    }
    Ok(entries)
}

fn format_page_label(
    store: &ObjectStore<'_>,
    spec: &BTreeMap<String, Value>,
    offset: u32,
) -> Result<String, DocsightError> {
    let prefix = match spec.get("P") {
        None | Some(Value::Null) => String::new(),
        Some(value) => match store.resolve(value)? {
            Value::String(bytes) => decode_pdf_string_exact(&bytes),
            _ => return Err(malformed("PDF page label prefix P must be a string")),
        },
    };
    let start = match spec.get("St") {
        None | Some(Value::Null) => 1_u32,
        Some(value) => match store.resolve(value)? {
            Value::Int(val) if val >= 1 => {
                u32::try_from(val).map_err(|_| malformed("PDF page label St out of range"))?
            }
            _ => return Err(malformed("PDF page label St must be an integer >= 1")),
        },
    };
    let style = match spec.get("S") {
        None | Some(Value::Null) => return Ok(prefix),
        Some(value) => match store.resolve(value)? {
            Value::Name(name) => name,
            _ => return Err(malformed("PDF page label style S must be a name")),
        },
    };
    let number = start
        .checked_add(offset)
        .ok_or_else(|| malformed("PDF page label number overflow"))?;
    let format = match style.as_str() {
        "D" => "decimal",
        "R" => "upperRoman",
        "r" => "lowerRoman",
        "A" => "upperLetter",
        "a" => "lowerLetter",
        other => {
            return Err(malformed(format!(
                "unsupported PDF page label style {other}"
            )));
        }
    };
    let suffix = format_ooxml_number(number, Some(format))?;
    Ok(format!("{prefix}{suffix}"))
}

pub(crate) fn parse_structure_tree(
    store: &ObjectStore<'_>,
    catalog: &BTreeMap<String, Value>,
    page_ref_to_number: &BTreeMap<ObjectRef, u32>,
) -> Result<Vec<StructureNode>, DocsightError> {
    let Some(root_value) = catalog.get("StructTreeRoot") else {
        return Ok(Vec::new());
    };
    let root_ref = match root_value {
        Value::Ref(reference) => Some(*reference),
        Value::Null => return Ok(Vec::new()),
        _ => None,
    };
    let root = match store.resolve(root_value)? {
        Value::Dict(dict) => dict,
        Value::Null => return Ok(Vec::new()),
        _ => return Err(malformed("Catalog StructTreeRoot must be a dictionary")),
    };
    if let Some(node_type) = root.get("Type")
        && !matches!(store.resolve(node_type)?, Value::Name(name) if name == "StructTreeRoot")
    {
        return Err(malformed("StructTreeRoot Type must be StructTreeRoot"));
    }
    let role_map = match root.get("RoleMap") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(value) => parse_role_map(store, value)?,
    };
    let Some(kids_value) = root.get("K") else {
        return Ok(Vec::new());
    };
    let mut active = BTreeSet::new();
    if let Some(reference) = root_ref {
        active.insert(reference);
    }
    let mut node_count = 0_usize;
    let mut nodes = Vec::new();
    let mut dummy_mcids = Vec::new();
    collect_structure_kids(
        store,
        kids_value,
        None,
        0,
        &role_map,
        page_ref_to_number,
        &mut active,
        &mut node_count,
        &mut nodes,
        &mut dummy_mcids,
    )?;
    Ok(nodes)
}

fn parse_role_map(
    store: &ObjectStore<'_>,
    value: &Value,
) -> Result<BTreeMap<String, String>, DocsightError> {
    let dict = match store.resolve(value)? {
        Value::Dict(dict) => dict,
        _ => return Err(malformed("StructTreeRoot RoleMap must be a dictionary")),
    };
    let mut map = BTreeMap::new();
    for (key, target) in dict {
        if let Value::Name(name) = store.resolve(&target)? {
            map.insert(key, name);
        }
    }
    Ok(map)
}

fn resolve_role(role: &str, role_map: &BTreeMap<String, String>) -> String {
    let mut current = role;
    let mut seen = BTreeSet::new();
    for _ in 0..MAX_ROLE_MAP_DEPTH {
        if !seen.insert(current) {
            break;
        }
        let Some(mapped) = role_map.get(current) else {
            break;
        };
        current = mapped.as_str();
    }
    current.to_owned()
}

#[allow(clippy::too_many_arguments)]
fn collect_structure_kids(
    store: &ObjectStore<'_>,
    kids_value: &Value,
    parent_page: Option<u32>,
    depth: usize,
    role_map: &BTreeMap<String, String>,
    page_ref_to_number: &BTreeMap<ObjectRef, u32>,
    active: &mut BTreeSet<ObjectRef>,
    node_count: &mut usize,
    children: &mut Vec<StructureNode>,
    mcids: &mut Vec<i64>,
) -> Result<(), DocsightError> {
    if depth > MAX_STRUCT_DEPTH {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF structure tree depth".to_owned(),
            limit: MAX_STRUCT_DEPTH as u64,
        });
    }
    let resolved_kids = store.resolve(kids_value)?;
    match resolved_kids {
        Value::Null => Ok(()),
        Value::Int(mcid) => {
            mcids.push(mcid);
            Ok(())
        }
        Value::Array(items) => {
            let kids_ref = match kids_value {
                Value::Ref(reference) => Some(*reference),
                _ => None,
            };
            if let Some(reference) = kids_ref
                && !active.insert(reference)
            {
                return Err(malformed("cycle detected in PDF structure tree"));
            }
            *node_count = node_count.saturating_add(1);
            if *node_count > MAX_STRUCT_NODES {
                if let Some(reference) = kids_ref {
                    active.remove(&reference);
                }
                return Err(DocsightError::ResourceLimit {
                    resource: "PDF structure tree nodes".to_owned(),
                    limit: MAX_STRUCT_NODES as u64,
                });
            }
            for item in items {
                collect_structure_item(
                    store,
                    &item,
                    parent_page,
                    depth,
                    role_map,
                    page_ref_to_number,
                    active,
                    node_count,
                    children,
                    mcids,
                )?;
            }
            if let Some(reference) = kids_ref {
                active.remove(&reference);
            }
            Ok(())
        }
        Value::Dict(_) => collect_structure_item(
            store,
            kids_value,
            parent_page,
            depth,
            role_map,
            page_ref_to_number,
            active,
            node_count,
            children,
            mcids,
        ),
        _ => Err(malformed("PDF structure tree K entry has invalid type")),
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_structure_item(
    store: &ObjectStore<'_>,
    item: &Value,
    parent_page: Option<u32>,
    depth: usize,
    role_map: &BTreeMap<String, String>,
    page_ref_to_number: &BTreeMap<ObjectRef, u32>,
    active: &mut BTreeSet<ObjectRef>,
    node_count: &mut usize,
    children: &mut Vec<StructureNode>,
    mcids: &mut Vec<i64>,
) -> Result<(), DocsightError> {
    if depth > MAX_STRUCT_DEPTH {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF structure tree depth".to_owned(),
            limit: MAX_STRUCT_DEPTH as u64,
        });
    }
    let reference = match item {
        Value::Ref(reference) => Some(*reference),
        _ => None,
    };
    let resolved = store.resolve(item)?;
    match resolved {
        Value::Null => Ok(()),
        Value::Int(mcid) => {
            mcids.push(mcid);
            Ok(())
        }
        Value::Dict(dict) => {
            let entry_type = match dict.get("Type") {
                Some(value) => match store.resolve(value)? {
                    Value::Name(name) => Some(name),
                    _ => None,
                },
                None => None,
            };
            if entry_type.as_deref() == Some("MCR") {
                if let Some(Value::Int(mcid)) =
                    dict.get("MCID").map(|v| store.resolve(v)).transpose()?
                {
                    mcids.push(mcid);
                }
                return Ok(());
            }
            if entry_type.as_deref() == Some("OBJR") {
                return Ok(());
            }
            if let Some(reference) = reference
                && !active.insert(reference)
            {
                return Err(malformed("cycle detected in PDF structure tree"));
            }
            *node_count = node_count.saturating_add(1);
            if *node_count > MAX_STRUCT_NODES {
                if let Some(reference) = reference {
                    active.remove(&reference);
                }
                return Err(DocsightError::ResourceLimit {
                    resource: "PDF structure tree nodes".to_owned(),
                    limit: MAX_STRUCT_NODES as u64,
                });
            }
            let raw_role = match dict.get("S") {
                Some(value) => match store.resolve(value)? {
                    Value::Name(name) => name,
                    _ => return Err(malformed("PDF structure element S must be a name")),
                },
                None => return Err(malformed("PDF structure element has no S role")),
            };
            let role = resolve_role(&raw_role, role_map);
            let page = match dict.get("Pg") {
                Some(Value::Ref(pg_ref)) => page_ref_to_number.get(pg_ref).copied().or(parent_page),
                _ => parent_page,
            };
            let alt_text = optional_text_field(store, &dict, "Alt")?;
            let actual_text = optional_text_field(store, &dict, "ActualText")?;
            let lang = optional_text_field(store, &dict, "Lang")?;
            let mut node_mcids = Vec::new();
            let mut node_children = Vec::new();
            if let Some(kids) = dict.get("K") {
                collect_structure_kids(
                    store,
                    kids,
                    page,
                    depth + 1,
                    role_map,
                    page_ref_to_number,
                    active,
                    node_count,
                    &mut node_children,
                    &mut node_mcids,
                )?;
            }
            if let Some(reference) = reference {
                active.remove(&reference);
            }
            children.push(StructureNode {
                role,
                origin: Origin::Structural,
                alt_text,
                actual_text,
                lang,
                page,
                mcids: node_mcids,
                children: node_children,
            });
            Ok(())
        }
        Value::Array(items) => {
            if let Some(reference) = reference
                && !active.insert(reference)
            {
                return Err(malformed("cycle detected in PDF structure tree"));
            }
            *node_count = node_count.saturating_add(1);
            if *node_count > MAX_STRUCT_NODES {
                if let Some(reference) = reference {
                    active.remove(&reference);
                }
                return Err(DocsightError::ResourceLimit {
                    resource: "PDF structure tree nodes".to_owned(),
                    limit: MAX_STRUCT_NODES as u64,
                });
            }
            for nested in items {
                collect_structure_item(
                    store,
                    &nested,
                    parent_page,
                    depth + 1,
                    role_map,
                    page_ref_to_number,
                    active,
                    node_count,
                    children,
                    mcids,
                )?;
            }
            if let Some(reference) = reference {
                active.remove(&reference);
            }
            Ok(())
        }
        _ => Err(malformed("PDF structure tree child has invalid type")),
    }
}

#[derive(Clone, Default)]
struct InheritedFormState {
    name_prefix: Option<String>,
    field_type: Option<String>,
    flags: u32,
    value: Option<String>,
    default_value: Option<String>,
}

struct FormCollector {
    active: BTreeSet<ObjectRef>,
    node_count: usize,
    fields: Vec<FormField>,
    consumed_widgets: BTreeSet<ObjectRef>,
}

pub(crate) fn parse_form_fields(
    store: &ObjectStore<'_>,
    catalog: &BTreeMap<String, Value>,
    pages: &[PageRecord],
    page_ref_to_number: &BTreeMap<ObjectRef, u32>,
    widget_to_page: &BTreeMap<ObjectRef, u32>,
) -> Result<(Vec<FormField>, BTreeSet<ObjectRef>), DocsightError> {
    let mut collector = FormCollector {
        active: BTreeSet::new(),
        node_count: 0,
        fields: Vec::new(),
        consumed_widgets: BTreeSet::new(),
    };

    if let Some(acroform_value) = catalog.get("AcroForm")
        && !matches!(acroform_value, Value::Null)
    {
        let acroform = match store.resolve(acroform_value)? {
            Value::Dict(dict) => dict,
            _ => return Err(malformed("Catalog AcroForm must be a dictionary")),
        };
        if let Some(field_list_value) = acroform.get("Fields") {
            let field_list = match store.resolve(field_list_value)? {
                Value::Array(items) => items,
                Value::Null => Vec::new(),
                _ => return Err(malformed("AcroForm Fields must be an array")),
            };
            for field_value in &field_list {
                collect_form_node(
                    store,
                    field_value,
                    InheritedFormState::default(),
                    0,
                    pages,
                    page_ref_to_number,
                    widget_to_page,
                    &mut collector,
                )?;
            }
        }
    }

    for (page_index, page) in pages.iter().enumerate() {
        let page_num =
            u32::try_from(page_index + 1).map_err(|_| malformed("page index overflow"))?;
        for annot in &page.annotations {
            let annot_ref = match annot {
                Value::Ref(reference) => Some(*reference),
                _ => None,
            };
            if let Some(reference) = annot_ref
                && collector.consumed_widgets.contains(&reference)
            {
                continue;
            }
            let dict = match store.resolve(annot)? {
                Value::Dict(dict) => dict,
                Value::Null => continue,
                _ => continue,
            };
            if !matches!(dict.get("Subtype"), Some(Value::Name(name)) if name == "Widget") {
                continue;
            }
            let inherited = inherit_parent_chain(store, &dict)?;
            let name = join_field_name(
                inherited.name_prefix.as_deref(),
                optional_text_field(store, &dict, "T")?.as_deref(),
            );
            let field_type_raw = optional_name_field(store, &dict, "FT")?.or(inherited.field_type);
            let Some(field_type_raw) = field_type_raw else {
                continue;
            };
            if let Some(reference) = annot_ref {
                collector.consumed_widgets.insert(reference);
            }
            if collector.fields.len() >= MAX_FORM_FIELDS {
                return Err(DocsightError::ResourceLimit {
                    resource: "PDF form fields".to_owned(),
                    limit: MAX_FORM_FIELDS as u64,
                });
            }
            let flags = optional_flags_field(store, &dict)?.unwrap_or(inherited.flags);
            let field_type = form_field_kind(&field_type_raw, flags)?;
            let value = optional_form_value(store, &dict, "V")?.or(inherited.value);
            let default_value =
                optional_form_value(store, &dict, "DV")?.or(inherited.default_value);
            let bbox = widget_bbox(store, &dict, pages, page_num)?;
            collector.fields.push(FormField {
                name,
                field_type,
                value,
                default_value,
                read_only: (flags & (1 << 0)) != 0,
                required: (flags & (1 << 1)) != 0,
                page: Some(page_num),
                bbox,
            });
        }
    }

    Ok((collector.fields, collector.consumed_widgets))
}

fn inherit_parent_chain(
    store: &ObjectStore<'_>,
    widget: &BTreeMap<String, Value>,
) -> Result<InheritedFormState, DocsightError> {
    let mut chain = Vec::new();
    let mut visited = BTreeSet::new();
    let mut current = widget.get("Parent").cloned();
    while let Some(parent_value) = current {
        if matches!(parent_value, Value::Null) {
            break;
        }
        if chain.len() >= MAX_FORM_DEPTH {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF form field depth".to_owned(),
                limit: MAX_FORM_DEPTH as u64,
            });
        }
        if let Value::Ref(reference) = parent_value
            && !visited.insert(reference)
        {
            return Err(malformed("cycle detected in PDF form field parent chain"));
        }
        let parent_dict = match store.resolve(&parent_value)? {
            Value::Dict(dict) => dict,
            _ => return Err(malformed("PDF form field Parent must be a dictionary")),
        };
        current = parent_dict.get("Parent").cloned();
        chain.push(parent_dict);
    }
    let mut state = InheritedFormState::default();
    for parent in chain.into_iter().rev() {
        let partial = optional_text_field(store, &parent, "T")?;
        let full = join_field_name(state.name_prefix.as_deref(), partial.as_deref());
        if !full.is_empty() {
            state.name_prefix = Some(full);
        }
        if let Some(ft) = optional_name_field(store, &parent, "FT")? {
            state.field_type = Some(ft);
        }
        if let Some(ff) = optional_flags_field(store, &parent)? {
            state.flags = ff;
        }
        if let Some(v) = optional_form_value(store, &parent, "V")? {
            state.value = Some(v);
        }
        if let Some(dv) = optional_form_value(store, &parent, "DV")? {
            state.default_value = Some(dv);
        }
    }
    Ok(state)
}

#[allow(clippy::too_many_arguments)]
fn collect_form_node(
    store: &ObjectStore<'_>,
    value: &Value,
    inherited: InheritedFormState,
    depth: usize,
    pages: &[PageRecord],
    page_ref_to_number: &BTreeMap<ObjectRef, u32>,
    widget_to_page: &BTreeMap<ObjectRef, u32>,
    collector: &mut FormCollector,
) -> Result<(), DocsightError> {
    if depth > MAX_FORM_DEPTH {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF form field depth".to_owned(),
            limit: MAX_FORM_DEPTH as u64,
        });
    }
    let reference = match value {
        Value::Ref(reference) => Some(*reference),
        Value::Null => return Ok(()),
        _ => None,
    };
    if let Some(reference) = reference
        && !collector.active.insert(reference)
    {
        return Err(malformed("cycle detected in PDF AcroForm fields"));
    }
    collector.node_count = collector.node_count.saturating_add(1);
    if collector.node_count > MAX_FORM_NODES {
        if let Some(reference) = reference {
            collector.active.remove(&reference);
        }
        return Err(DocsightError::ResourceLimit {
            resource: "PDF form field nodes".to_owned(),
            limit: MAX_FORM_NODES as u64,
        });
    }
    let dict = match store.resolve(value)? {
        Value::Dict(dict) => dict,
        Value::Null => {
            if let Some(reference) = reference {
                collector.active.remove(&reference);
            }
            return Ok(());
        }
        _ => return Err(malformed("PDF form field must be a dictionary")),
    };

    let partial = optional_text_field(store, &dict, "T")?;
    let name = join_field_name(inherited.name_prefix.as_deref(), partial.as_deref());
    let field_type_raw = optional_name_field(store, &dict, "FT")?.or(inherited.field_type);
    let flags = optional_flags_field(store, &dict)?.unwrap_or(inherited.flags);
    let field_val = optional_form_value(store, &dict, "V")?.or(inherited.value);
    let default_val = optional_form_value(store, &dict, "DV")?.or(inherited.default_value);

    let kids = match dict.get("Kids") {
        None | Some(Value::Null) => None,
        Some(kids_value) => match store.resolve(kids_value)? {
            Value::Array(items) => Some(items),
            Value::Null => None,
            _ => return Err(malformed("PDF form field Kids must be an array")),
        },
    };

    if let Some(kids) = kids {
        let mut child_field_found = false;
        let mut first_widget_placement: Option<(Option<u32>, Option<Rect>)> = None;
        for kid in &kids {
            let kid_ref = match kid {
                Value::Ref(reference) => Some(*reference),
                _ => None,
            };
            if let Some(kid_ref) = kid_ref
                && collector.active.contains(&kid_ref)
            {
                return Err(malformed("cycle detected in PDF AcroForm fields"));
            }
            let kid_dict = match store.resolve(kid)? {
                Value::Dict(dict) => dict,
                Value::Null => continue,
                _ => return Err(malformed("PDF form field kid must be a dictionary")),
            };
            let has_name = optional_text_field(store, &kid_dict, "T")?.is_some();
            let has_kids = kid_dict.contains_key("Kids");
            let is_widget =
                matches!(kid_dict.get("Subtype"), Some(Value::Name(name)) if name == "Widget");
            if has_name || has_kids || !is_widget {
                child_field_found = true;
                let next_state = InheritedFormState {
                    name_prefix: (!name.is_empty()).then(|| name.clone()),
                    field_type: field_type_raw.clone(),
                    flags,
                    value: field_val.clone(),
                    default_value: default_val.clone(),
                };
                collect_form_node(
                    store,
                    kid,
                    next_state,
                    depth + 1,
                    pages,
                    page_ref_to_number,
                    widget_to_page,
                    collector,
                )?;
            } else {
                if let Some(kid_ref) = kid_ref {
                    collector.consumed_widgets.insert(kid_ref);
                }
                if first_widget_placement.is_none() {
                    let page = widget_page(&kid_dict, kid_ref, page_ref_to_number, widget_to_page);
                    let bbox = match page {
                        Some(page_num) => widget_bbox(store, &kid_dict, pages, page_num)?,
                        None => None,
                    };
                    first_widget_placement = Some((page, bbox));
                }
            }
        }
        if !child_field_found && let Some(ft_raw) = field_type_raw {
            if collector.fields.len() >= MAX_FORM_FIELDS {
                return Err(DocsightError::ResourceLimit {
                    resource: "PDF form fields".to_owned(),
                    limit: MAX_FORM_FIELDS as u64,
                });
            }
            let (page, bbox) = first_widget_placement.unwrap_or((None, None));
            collector.fields.push(FormField {
                name,
                field_type: form_field_kind(&ft_raw, flags)?,
                value: field_val,
                default_value: default_val,
                read_only: (flags & (1 << 0)) != 0,
                required: (flags & (1 << 1)) != 0,
                page,
                bbox,
            });
        }
    } else if let Some(ft_raw) = field_type_raw {
        if let Some(reference) = reference {
            collector.consumed_widgets.insert(reference);
        }
        if collector.fields.len() >= MAX_FORM_FIELDS {
            return Err(DocsightError::ResourceLimit {
                resource: "PDF form fields".to_owned(),
                limit: MAX_FORM_FIELDS as u64,
            });
        }
        let page = widget_page(&dict, reference, page_ref_to_number, widget_to_page);
        let bbox = match page {
            Some(page_num) => widget_bbox(store, &dict, pages, page_num)?,
            None => None,
        };
        collector.fields.push(FormField {
            name,
            field_type: form_field_kind(&ft_raw, flags)?,
            value: field_val,
            default_value: default_val,
            read_only: (flags & (1 << 0)) != 0,
            required: (flags & (1 << 1)) != 0,
            page,
            bbox,
        });
    }

    if let Some(reference) = reference {
        collector.active.remove(&reference);
    }
    Ok(())
}

fn form_field_kind(raw: &str, flags: u32) -> Result<FormFieldKind, DocsightError> {
    match raw {
        "Tx" => Ok(FormFieldKind::Text),
        "Ch" => Ok(FormFieldKind::Choice),
        "Sig" => Ok(FormFieldKind::Signature),
        "Btn" => {
            if (flags & (1 << 15)) != 0 {
                Ok(FormFieldKind::Radio)
            } else if (flags & (1 << 16)) != 0 {
                Ok(FormFieldKind::Pushbutton)
            } else {
                Ok(FormFieldKind::Checkbox)
            }
        }
        other => Err(malformed(format!(
            "unsupported PDF form field type {other}"
        ))),
    }
}

fn widget_page(
    dict: &BTreeMap<String, Value>,
    reference: Option<ObjectRef>,
    page_ref_to_number: &BTreeMap<ObjectRef, u32>,
    widget_to_page: &BTreeMap<ObjectRef, u32>,
) -> Option<u32> {
    if let Some(Value::Ref(pg_ref)) = dict.get("P")
        && let Some(&page_num) = page_ref_to_number.get(pg_ref)
    {
        return Some(page_num);
    }
    reference.and_then(|r| widget_to_page.get(&r).copied())
}

fn widget_bbox(
    store: &ObjectStore<'_>,
    dict: &BTreeMap<String, Value>,
    pages: &[PageRecord],
    page_num: u32,
) -> Result<Option<Rect>, DocsightError> {
    let Some(rect_value) = dict.get("Rect") else {
        return Ok(None);
    };
    let page = pages
        .get((page_num - 1) as usize)
        .ok_or_else(|| malformed("PDF widget references unknown page"))?;
    let native = parse_box(store, rect_value)?;
    Ok(Some(page.transform.transform_rect(
        native.x0, native.y0, native.x1, native.y1,
    )?))
}

fn join_field_name(prefix: Option<&str>, partial: Option<&str>) -> String {
    match (prefix, partial) {
        (Some(p), Some(t)) if !p.is_empty() && !t.is_empty() => format!("{p}.{t}"),
        (Some(p), _) if !p.is_empty() => p.to_owned(),
        (_, Some(t)) => t.to_owned(),
        _ => String::new(),
    }
}

pub(crate) fn parse_attachments(
    store: &ObjectStore<'_>,
    catalog: &BTreeMap<String, Value>,
    pages: &[PageRecord],
) -> Result<Vec<AttachmentRecord>, DocsightError> {
    let mut records = Vec::new();
    let mut seen_specs = BTreeSet::new();

    if let Some(names_value) = catalog.get("Names")
        && !matches!(names_value, Value::Null)
    {
        let names = match store.resolve(names_value)? {
            Value::Dict(dict) => dict,
            _ => return Err(malformed("Catalog Names must be a dictionary")),
        };
        if let Some(embedded_files) = names.get("EmbeddedFiles")
            && !matches!(embedded_files, Value::Null)
        {
            let mut entries = Vec::new();
            let mut active = BTreeSet::new();
            let mut node_count = 0_usize;
            collect_name_tree(
                store,
                embedded_files,
                0,
                &mut active,
                &mut node_count,
                &mut entries,
            )?;
            for (fallback_name, spec_value) in entries {
                if let Some(record) = extract_attachment(
                    store,
                    &spec_value,
                    Some(fallback_name.as_str()),
                    &mut seen_specs,
                )? {
                    records.push(record);
                }
            }
        }
    }

    for page in pages {
        for annot in &page.annotations {
            let dict = match store.resolve(annot)? {
                Value::Dict(dict) => dict,
                Value::Null => continue,
                _ => continue,
            };
            if !matches!(dict.get("Subtype"), Some(Value::Name(name)) if name == "FileAttachment") {
                continue;
            }
            let Some(fs_value) = dict.get("FS") else {
                continue;
            };
            if let Some(record) = extract_attachment(store, fs_value, None, &mut seen_specs)? {
                records.push(record);
            }
        }
    }

    Ok(records)
}

fn extract_attachment(
    store: &ObjectStore<'_>,
    spec_value: &Value,
    fallback_name: Option<&str>,
    seen_specs: &mut BTreeSet<ObjectRef>,
) -> Result<Option<AttachmentRecord>, DocsightError> {
    if let Value::Ref(reference) = spec_value
        && !seen_specs.insert(*reference)
    {
        return Ok(None);
    }
    let spec = match store.resolve(spec_value)? {
        Value::Dict(dict) => dict,
        Value::Null => return Ok(None),
        _ => return Err(malformed("PDF file specification must be a dictionary")),
    };
    let name = optional_text_field(store, &spec, "UF")?
        .or(optional_text_field(store, &spec, "F")?)
        .or_else(|| fallback_name.map(str::to_owned))
        .ok_or_else(|| malformed("PDF attachment has no filename"))?;
    let description = optional_text_field(store, &spec, "Desc")?;
    let ef_dict = match spec.get("EF") {
        Some(value) => match store.resolve(value)? {
            Value::Dict(dict) => dict,
            _ => return Err(malformed("PDF file specification EF must be a dictionary")),
        },
        None => return Ok(None),
    };
    let stream_value = ef_dict
        .get("UF")
        .or_else(|| ef_dict.get("F"))
        .ok_or_else(|| malformed("PDF attachment EF has no embedded file stream"))?;
    let Value::Stream(stream) = store.resolve(stream_value)? else {
        return Err(malformed(
            "PDF attachment EF entry must resolve to a stream",
        ));
    };
    let mime_type = match stream.dict.get("Subtype") {
        Some(value) => match store.resolve(value)? {
            Value::Name(name) => Some(name),
            _ => None,
        },
        None => None,
    };
    let decoded = decode_stream(&stream, store.bytes)?;
    let size_bytes = decoded.len() as u64;
    let sha256 = sha256_hex(&decoded);
    Ok(Some(AttachmentRecord {
        name,
        description,
        mime_type,
        size_bytes,
        sha256,
    }))
}

fn collect_name_tree(
    store: &ObjectStore<'_>,
    node_value: &Value,
    depth: usize,
    active: &mut BTreeSet<ObjectRef>,
    node_count: &mut usize,
    entries: &mut Vec<(String, Value)>,
) -> Result<(), DocsightError> {
    if depth > MAX_TREE_DEPTH {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF name tree depth".to_owned(),
            limit: MAX_TREE_DEPTH as u64,
        });
    }
    let reference = match node_value {
        Value::Ref(reference) => Some(*reference),
        Value::Null => return Ok(()),
        _ => None,
    };
    if let Some(reference) = reference
        && !active.insert(reference)
    {
        return Err(malformed("cycle detected in PDF name tree"));
    }
    *node_count = node_count.saturating_add(1);
    if *node_count > MAX_TREE_NODES {
        if let Some(reference) = reference {
            active.remove(&reference);
        }
        return Err(DocsightError::ResourceLimit {
            resource: "PDF name tree nodes".to_owned(),
            limit: MAX_TREE_NODES as u64,
        });
    }
    let dict = match store.resolve(node_value)? {
        Value::Dict(dict) => dict,
        Value::Null => {
            if let Some(reference) = reference {
                active.remove(&reference);
            }
            return Ok(());
        }
        _ => return Err(malformed("PDF name tree node must be a dictionary")),
    };
    if let Some(names_value) = dict.get("Names") {
        let items = match store.resolve(names_value)? {
            Value::Array(items) => items,
            _ => return Err(malformed("PDF name tree Names must be an array")),
        };
        if !items.len().is_multiple_of(2) {
            return Err(malformed("PDF name tree Names array must hold pairs"));
        }
        for pair in items.chunks_exact(2) {
            if entries.len() >= MAX_TREE_ENTRIES {
                return Err(DocsightError::ResourceLimit {
                    resource: "PDF name tree entries".to_owned(),
                    limit: MAX_TREE_ENTRIES as u64,
                });
            }
            let key = match store.resolve(&pair[0])? {
                Value::String(bytes) => decode_pdf_string_exact(&bytes),
                _ => return Err(malformed("PDF name tree key must be a string")),
            };
            entries.push((key, pair[1].clone()));
        }
    }
    if let Some(kids_value) = dict.get("Kids") {
        let kids = match store.resolve(kids_value)? {
            Value::Array(items) => items,
            _ => return Err(malformed("PDF name tree Kids must be an array")),
        };
        for kid in &kids {
            collect_name_tree(store, kid, depth + 1, active, node_count, entries)?;
        }
    }
    if let Some(reference) = reference {
        active.remove(&reference);
    }
    Ok(())
}

fn collect_number_tree(
    store: &ObjectStore<'_>,
    node_value: &Value,
    depth: usize,
    active: &mut BTreeSet<ObjectRef>,
    node_count: &mut usize,
    entries: &mut BTreeMap<u32, Value>,
    count: &mut usize,
) -> Result<(), DocsightError> {
    if depth > MAX_TREE_DEPTH {
        return Err(DocsightError::ResourceLimit {
            resource: "PDF number tree depth".to_owned(),
            limit: MAX_TREE_DEPTH as u64,
        });
    }
    let reference = match node_value {
        Value::Ref(reference) => Some(*reference),
        Value::Null => return Ok(()),
        _ => None,
    };
    if let Some(reference) = reference
        && !active.insert(reference)
    {
        return Err(malformed("cycle detected in PDF number tree"));
    }
    *node_count = node_count.saturating_add(1);
    if *node_count > MAX_TREE_NODES {
        if let Some(reference) = reference {
            active.remove(&reference);
        }
        return Err(DocsightError::ResourceLimit {
            resource: "PDF number tree nodes".to_owned(),
            limit: MAX_TREE_NODES as u64,
        });
    }
    let dict = match store.resolve(node_value)? {
        Value::Dict(dict) => dict,
        Value::Null => {
            if let Some(reference) = reference {
                active.remove(&reference);
            }
            return Ok(());
        }
        _ => return Err(malformed("PDF number tree node must be a dictionary")),
    };
    if let Some(nums_value) = dict.get("Nums") {
        let items = match store.resolve(nums_value)? {
            Value::Array(items) => items,
            _ => return Err(malformed("PDF number tree Nums must be an array")),
        };
        if !items.len().is_multiple_of(2) {
            return Err(malformed("PDF number tree Nums array must hold pairs"));
        }
        for pair in items.chunks_exact(2) {
            *count = count.saturating_add(1);
            if *count > MAX_TREE_ENTRIES {
                return Err(DocsightError::ResourceLimit {
                    resource: "PDF number tree entries".to_owned(),
                    limit: MAX_TREE_ENTRIES as u64,
                });
            }
            let key = match store.resolve(&pair[0])? {
                Value::Int(val) if val >= 0 => {
                    u32::try_from(val).map_err(|_| malformed("PDF number tree key out of range"))?
                }
                _ => {
                    return Err(malformed(
                        "PDF number tree key must be a non-negative integer",
                    ));
                }
            };
            if entries.insert(key, pair[1].clone()).is_some() {
                return Err(malformed(format!("duplicate PDF number tree key {key}")));
            }
        }
    }
    if let Some(kids_value) = dict.get("Kids") {
        let kids = match store.resolve(kids_value)? {
            Value::Array(items) => items,
            _ => return Err(malformed("PDF number tree Kids must be an array")),
        };
        for kid in &kids {
            collect_number_tree(store, kid, depth + 1, active, node_count, entries, count)?;
        }
    }
    if let Some(reference) = reference {
        active.remove(&reference);
    }
    Ok(())
}

fn optional_text_field(
    store: &ObjectStore<'_>,
    dict: &BTreeMap<String, Value>,
    key: &str,
) -> Result<Option<String>, DocsightError> {
    let Some(value) = dict.get(key) else {
        return Ok(None);
    };
    match store.resolve(value)? {
        Value::Null => Ok(None),
        Value::String(bytes) => Ok(decode_pdf_text_string(&bytes)),
        _ => Err(malformed(format!("PDF dictionary {key} must be a string"))),
    }
}

fn optional_name_field(
    store: &ObjectStore<'_>,
    dict: &BTreeMap<String, Value>,
    key: &str,
) -> Result<Option<String>, DocsightError> {
    let Some(value) = dict.get(key) else {
        return Ok(None);
    };
    match store.resolve(value)? {
        Value::Null => Ok(None),
        Value::Name(name) => Ok(Some(name)),
        _ => Err(malformed(format!("PDF dictionary {key} must be a name"))),
    }
}

fn optional_flags_field(
    store: &ObjectStore<'_>,
    dict: &BTreeMap<String, Value>,
) -> Result<Option<u32>, DocsightError> {
    let Some(value) = dict.get("Ff") else {
        return Ok(None);
    };
    match store.resolve(value)? {
        Value::Null => Ok(None),
        Value::Int(val) if val >= 0 => {
            Ok(Some(u32::try_from(val).map_err(|_| {
                malformed("PDF form field Ff out of range")
            })?))
        }
        Value::Int(_) => Err(malformed("PDF form field Ff must be non-negative")),
        _ => Err(malformed("PDF form field Ff must be an integer")),
    }
}

fn optional_form_value(
    store: &ObjectStore<'_>,
    dict: &BTreeMap<String, Value>,
    key: &str,
) -> Result<Option<String>, DocsightError> {
    let Some(value) = dict.get(key) else {
        return Ok(None);
    };
    match store.resolve(value)? {
        Value::Null => Ok(None),
        Value::String(bytes) => Ok(decode_pdf_text_string(&bytes)),
        Value::Name(name) => Ok(Some(name)),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in &items {
                match store.resolve(item)? {
                    Value::String(bytes) => {
                        if let Some(text) = decode_pdf_text_string(&bytes) {
                            parts.push(text);
                        }
                    }
                    Value::Name(name) => parts.push(name),
                    Value::Null => {}
                    _ => {
                        return Err(malformed(format!(
                            "PDF form {key} array item has invalid type"
                        )));
                    }
                }
            }
            if parts.is_empty() {
                Ok(None)
            } else {
                Ok(Some(parts.join(", ")))
            }
        }
        _ => Err(malformed(format!("PDF form {key} has invalid value type"))),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut encoded = [0_u8; 64];
    for (idx, &byte) in digest.iter().enumerate() {
        encoded[idx * 2] = LOWER_HEX[usize::from(byte >> 4)];
        encoded[idx * 2 + 1] = LOWER_HEX[usize::from(byte & 0x0f)];
    }
    String::from_utf8(encoded.to_vec()).unwrap_or_default()
}
