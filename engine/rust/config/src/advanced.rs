// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Shared by the settings window, launch preflight and renderer. One table
//! supplies the whole set, including defaults for any keys that are absent.
use crate::tuning::{Rule, Tuning};
use toml_edit::{DocumentMut, Item, TableLike};

pub fn keys() -> impl Iterator<Item = &'static str> {
    [
        "output_route",
        "copy_queue",
        "nvidia_transfer_queue",
        "buffer_copy",
        "isolate_output",
        "isolated_overlap",
        "prefer_mailbox",
        "anti_lag_target",
        "compatibility",
        "cadence_history",
        "midpoint_history",
        "target_early_wake",
        "target_late_grace",
        "target_wake_history",
        "target_reflex_headroom",
    ]
    .into_iter()
    .chain(Rule::ALL.iter().map(|rule| rule.spec().0))
}

/// Older files stored these values on profiles. Use the same initial set
/// for every game, even before the first save in the new settings window.
pub fn legacy(doc: &DocumentMut) -> Option<&dyn TableLike> {
    let global = doc.get("global").and_then(Item::as_table_like);
    if global.is_some_and(|table| keys().any(|key| table.contains_key(key))) {
        return None;
    }
    let default = global
        .and_then(|table| table.get("default_profile")?.as_str())
        .filter(|name| !name.is_empty());
    let profiles = doc.get("profile")?;
    let mut tables = profiles
        .as_array_of_tables()
        .into_iter()
        .flat_map(|tables| tables.iter().map(|t| t as &dyn TableLike))
        .chain(profiles.as_array().into_iter().flat_map(|array| {
            array
                .iter()
                .filter_map(|value| value.as_inline_table().map(|t| t as &dyn TableLike))
        }));
    let first = tables.next()?;
    let Some(name) = default else {
        return Some(first);
    };
    std::iter::once(first)
        .chain(tables)
        .find(|table| table.get("name").and_then(Item::as_str) == Some(name))
        .or(Some(first))
}

pub fn source(doc: &DocumentMut) -> Option<&dyn TableLike> {
    legacy(doc).or_else(|| doc.get("global")?.as_table_like())
}

/// A GPU's first edit copies the shared settings. Each named table then
/// stands alone. With no recognized settings it follows the shared set again.
pub fn gpus(doc: &DocumentMut) -> impl Iterator<Item = (&str, &dyn TableLike)> {
    doc.get("gpu_settings")
        .and_then(Item::as_table_like)
        .into_iter()
        .flat_map(|tables| tables.iter())
        .filter_map(|(name, item)| {
            let table = item.as_table_like()?;
            (!name.is_empty() && keys().any(|key| table.contains_key(key))).then_some((name, table))
        })
}

pub fn tuning(table: &dyn TableLike) -> Tuning {
    Tuning::read(
        |key| table.get(key)?.as_bool(),
        |key| table.get(key)?.as_integer(),
    )
}
