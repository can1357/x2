//! Tiered lossless hot reload for `.sui` components (`SuiRuntime::reload`).
//!
//! 1. **Error boundary**: syntax/compile errors leave every live instance untouched on its
//!    last-good state and report exact `.sui` `file:line:col` via [`UiHost::report_error`].
//! 2. **Tier 1 (Style-only)**: calls [`UiHost::replace_sheet`] — zero DOM nodes touched, zero
//!    state touched.
//! 3. **Tier 2 (Template diff — `reconcile_blueprint`)**: walks old vs. new [`BlueprintNode`]
//!    trees in lockstep, patching changed static classes/attrs/text on existing live
//!    [`HostNode`]s (preserving focus, caret, scroll offsets, and live state).
//! 4. **Tier 3 (Script diff)**: re-executes updated definitions (`def`, classes, `@shortcut`,
//!    new variables) into the existing component module dict while preserving live values for
//!    unchanged state variable names!

use std::collections::{HashMap, HashSet};

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::Gc;
use vm::VmThread;

use crate::ast::ScriptLang;
use crate::compile::compile_sui;
use crate::host::{ErrorDiagnostic, HostNode, UiHost};
use crate::reactive::{instrument_python_script, instrument_ts_script};
use crate::runtime::{InstanceId, SuiRuntime, exec_component_script, is_callable};
use crate::template::{BlueprintKind, CompiledSui, CompiledTemplate};

/// Which hot-reload tier executed for a given `.sui` file edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadTier {
    /// No semantic changes detected.
    Unchanged,
    /// Only `<style>` changed; replaced CSS sheet in place without touching DOM or state.
    StyleOnly,
    /// Template changed (and optionally `<style>`); patched blueprint in place preserving state.
    Template,
    /// `<script>` changed (and optionally template/style); re-executed definitions while
    /// preserving live state variables.
    Script,
    /// Syntax or compile error: live instances remain frozen on last-good state.
    ErrorPreserved,
}

/// Summary returned by [`SuiRuntime::reload`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadOutcome {
    /// Highest tier applied across matching live instances.
    pub tier: ReloadTier,
    /// Number of mounted instances updated.
    pub instances_updated: usize,
    /// Optional diagnostic when `tier == ReloadTier::ErrorPreserved`.
    pub error: Option<ErrorDiagnostic>,
}

impl SuiRuntime {
    /// Hot-reloads all live instances mounted from `path` with `new_source`.
    pub fn reload(
        &mut self,
        vm: &mut VmThread,
        path: &str,
        new_source: &str,
        host: &mut dyn UiHost,
    ) -> ReloadOutcome {
        let matching_ids: Vec<InstanceId> = self
            .instances
            .values()
            .filter(|i| i.path == path && i.compiled.is_some())
            .map(|i| i.id)
            .collect();

        let new_compiled = match compile_sui(path, new_source) {
            Ok(c) => c,
            Err(err) => {
                let diag = ErrorDiagnostic {
                    file: err.file,
                    line: Some(err.line),
                    col: Some(err.col),
                    message: err.message,
                };
                for &id in &matching_ids {
                    if let Some(inst) = self.instances.get(&id) {
                        host.report_error(inst.parent, &diag);
                    }
                }
                return ReloadOutcome {
                    tier: ReloadTier::ErrorPreserved,
                    instances_updated: 0,
                    error: Some(diag),
                };
            }
        };

        self.compiled_by_path
            .insert(path.to_owned(), new_compiled.clone());

        let mut highest_tier = ReloadTier::Unchanged;
        let mut updated = 0usize;

        for id in matching_ids {
            let tier = self.reload_instance(vm, id, &new_compiled, host);
            updated += 1;
            if tier_rank(tier) > tier_rank(highest_tier) {
                highest_tier = tier;
            }
        }

        ReloadOutcome {
            tier: highest_tier,
            instances_updated: updated,
            error: None,
        }
    }

    fn reload_instance(
        &mut self,
        vm: &mut VmThread,
        id: InstanceId,
        new_compiled: &CompiledSui,
        host: &mut dyn UiHost,
    ) -> ReloadTier {
        let Some(old_compiled) = self.instances.get(&id).and_then(|i| i.compiled.clone()) else {
            return ReloadTier::Unchanged;
        };

        let old_style_hash = old_compiled.style.as_ref().map(|s| s.content_hash);
        let new_style_hash = new_compiled.style.as_ref().map(|s| s.content_hash);
        let style_changed = old_style_hash != new_style_hash;

        let old_script_hash = old_compiled.script.as_ref().map(|s| s.content_hash);
        let new_script_hash = new_compiled.script.as_ref().map(|s| s.content_hash);
        let script_changed = old_script_hash != new_script_hash;

        let template_changed = old_compiled.template_hash != new_compiled.template_hash;

        if !style_changed && !script_changed && !template_changed {
            return ReloadTier::Unchanged;
        }

        // 1. Hot-swap stylesheet in place whenever `<style>` changed.
        if style_changed {
            let cur_sheet = self.instances.get(&id).and_then(|i| i.sheet_id);
            match (cur_sheet, &new_compiled.style) {
                (Some(sid), Some(st)) => {
                    if let Err(err) = host.replace_sheet(sid, &st.css) {
                        self.report_instance_error(id, host, None, format!("css reload: {err}"));
                    }
                }
                (None, Some(st)) => {
                    if let Ok(sid) = host.mount_sheet(&st.scope, &st.css)
                        && let Some(inst) = self.instances.get_mut(&id)
                    {
                        inst.sheet_id = Some(sid);
                    }
                }
                (Some(sid), None) => {
                    let _ = host.replace_sheet(sid, "");
                }
                (None, None) => {}
            }
        }

        // Tier 1 fast exit: style-only edit touches ZERO DOM nodes and ZERO script state!
        if !template_changed && !script_changed {
            if let Some(inst) = self.instances.get_mut(&id) {
                inst.compiled = Some(new_compiled.clone());
            }
            return ReloadTier::StyleOnly;
        }

        // Tier 3: Script reload preserving live state variable values!
        if script_changed
            && let Some(new_script) = &new_compiled.script
        {
            let globals_root = self.instances[&id].globals_root;
            let globals = Self::get_root(vm, globals_root);

            // Snapshot live non-callable, non-dunder state variables before re-executing.
            let mut preserved: Vec<(Value, Value)> = Vec::new();
            if let Some(gdict) = Gc::<Dict>::exact(globals) {
                let mut cursor = 0;
                while let Some((k, v)) = dict::next_item(gdict, &mut cursor) {
                    if let Some(ks) = Gc::<Str>::exact(k) {
                        let name = ks.to_string();
                        if !name.starts_with("__")
                            && name != "shortcut"
                            && name != "effect"
                            && !is_callable(vm, v)
                        {
                            preserved.push((k, v));
                        }
                    }
                }
            }

            // Install a fresh `@shortcut(...)` collector list so updated chords replace old ones.
            let new_shortcuts_list = Gc::<Dict>::exact(globals)
                .and_then(|gdict| Self::install_shortcut_decorator(vm, gdict).ok());

            let (instrumented, new_dep_info) = match new_script.lang {
                ScriptLang::Python => instrument_python_script(&new_script.source),
                ScriptLang::TypeScript => instrument_ts_script(&new_script.source),
            };
            if let Err(msg) = exec_component_script(
                vm,
                &new_compiled.path,
                new_script.lang,
                &instrumented,
                globals,
            ) {
                self.report_instance_error(id, host, Some(new_script.start_line), msg);
                return ReloadTier::ErrorPreserved;
            }

            // Restore preserved live state values for every variable still defined in the script!
            if let Some(gdict) = Gc::<Dict>::exact(globals) {
                for (k, old_val) in preserved {
                    if let Ok(Some(new_val)) = dict::lookup(&mut vm.rt, gdict, k)
                        && !is_callable(vm, new_val)
                    {
                        let _ = dict::setitem(&mut vm.rt, gdict, k, old_val);
                    }
                }
            }

            // Replace old `@shortcut(...)` bindings with the newly evaluated ones.
            let (parent, old_shortcuts) = self
                .instances
                .get_mut(&id)
                .map_or((HostNode(0), Vec::new()), |inst| {
                    inst.lang = new_script.lang;
                    inst.dep_info = new_dep_info;
                    (inst.parent, std::mem::take(&mut inst.shortcuts))
                });
            for hid in old_shortcuts {
                self.handlers.remove(&hid);
            }
            host.clear_shortcuts(parent);
            if let Some(slist) = new_shortcuts_list {
                let bound = self.bind_collected_shortcuts(vm, id, parent, slist, host);
                if let Some(inst) = self.instances.get_mut(&id) {
                    inst.shortcuts = bound;
                }
            }

            // Clear stale memo & compiled expression caches so updated helper functions recompute cleanly!
            let mut bus = self.bus.borrow_mut();
            self.memos.remove_instance(&mut bus, id.0);
            drop(bus);
            self.clear_instance_caches(vm, id);
            self.sync_all_pub_masks(vm);
        }

        // Tier 2: Reconcile blueprint in place when structure matches, preserving live HostNodes!
        if template_changed {
            let root_frag = self.instances.get(&id).and_then(|i| i.root_fragment);
            if let Some(frag_id) = root_frag {
                let reconciled = self.reconcile_blueprint(
                    vm,
                    id,
                    frag_id,
                    &old_compiled.template,
                    &new_compiled.template,
                    host,
                );
                if !reconciled {
                    // Structural divergence: remount root fragment while preserving script globals!
                    let parent = self.instances[&id].parent;
                    self.unmount_fragment(vm, frag_id, host);
                    let new_frag = self.mount_fragment(
                        vm,
                        id,
                        new_compiled.template.clone(),
                        host,
                        parent,
                        None,
                        Vec::new(),
                        Vec::new(),
                        None,
                    );
                    if let Some(inst) = self.instances.get_mut(&id) {
                        inst.root_fragment = Some(new_frag);
                    }
                }
            }
        } else if script_changed {
            // Re-evaluate template slots/blocks against newly updated functions while keeping DOM!
            if let Some(frag_id) = self.instances.get(&id).and_then(|i| i.root_fragment) {
                self.refresh_fragment(vm, frag_id, host);
            }
        }

        if let Some(inst) = self.instances.get_mut(&id) {
            inst.compiled = Some(new_compiled.clone());
        }

        if script_changed {
            ReloadTier::Script
        } else {
            ReloadTier::Template
        }
    }

    /// Patches an existing mounted fragment in place when old and new [`CompiledTemplate`] share
    /// compatible static node skeletons (same root/node count and matching tags/kinds).
    ///
    /// Preserves live [`HostNode`] identity (focus, caret, scroll offsets, open layers!) while
    /// updating changed static classes, static attrs, literal text, and re-evaluating updated
    /// patch slots! Returns `false` if structural remount is required.
    fn reconcile_blueprint(
        &mut self,
        vm: &mut VmThread,
        instance: InstanceId,
        frag_id: usize,
        old_tpl: &CompiledTemplate,
        new_tpl: &CompiledTemplate,
        host: &mut dyn UiHost,
    ) -> bool {
        if old_tpl.nodes.len() != new_tpl.nodes.len()
            || old_tpl.roots != new_tpl.roots
            || old_tpl.blocks.len() != new_tpl.blocks.len()
            || old_tpl.directives != new_tpl.directives
        {
            return false;
        }
        // Verify each blueprint node keeps compatible kind and child topology.
        for (o, n) in old_tpl.nodes.iter().zip(&new_tpl.nodes) {
            let same_kind = match (&o.kind, &n.kind) {
                (BlueprintKind::Element(a), BlueprintKind::Element(b)) => a == b,
                (BlueprintKind::Text(_), BlueprintKind::Text(_)) => true,
                (BlueprintKind::Icon(_), BlueprintKind::Icon(_)) => true,
                _ => false,
            };
            if !same_kind || o.children != n.children {
                return false;
            }
        }
        // Blocks must have matching structure to preserve in-place without remounting.
        if old_tpl.blocks != new_tpl.blocks {
            return false;
        }

        let live_nodes: Vec<HostNode> = match self.fragments.get(frag_id).and_then(Option::as_ref) {
            Some(f) => f.nodes.clone(),
            None => return false,
        };

        // Patch static differences directly on the live `HostNode`s!
        for (i, (o, n)) in old_tpl.nodes.iter().zip(&new_tpl.nodes).enumerate() {
            let hn = live_nodes[i];
            match (&o.kind, &n.kind) {
                (BlueprintKind::Text(ot), BlueprintKind::Text(nt)) if ot != nt => {
                    host.set_text(hn, nt);
                }
                (BlueprintKind::Icon(oi), BlueprintKind::Icon(ni)) if oi != ni => {
                    host.set_text(hn, ni);
                }
                _ => {}
            }
            if o.static_classes != n.static_classes {
                let old_set: HashSet<&str> = o.static_classes.iter().map(String::as_str).collect();
                let new_set: HashSet<&str> = n.static_classes.iter().map(String::as_str).collect();
                for &cls in old_set.difference(&new_set) {
                    host.toggle_class(hn, cls, false);
                }
                for &cls in new_set.difference(&old_set) {
                    host.toggle_class(hn, cls, true);
                }
            }
            if o.static_attrs != n.static_attrs {
                let old_map: HashMap<&str, &str> = o
                    .static_attrs
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                let new_map: HashMap<&str, &str> = n
                    .static_attrs
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                for &k in old_map.keys() {
                    if !new_map.contains_key(k) {
                        host.set_attr(hn, k, None);
                    }
                }
                for (&k, &v) in &new_map {
                    if old_map.get(k) != Some(&v) {
                        host.set_attr(hn, k, Some(v));
                    }
                }
            }
        }

        // Reconcile `PatchSlot` subscriptions when slots changed.
        if old_tpl.slots != new_tpl.slots {
            let old_subs: Vec<_> = self.fragments[frag_id]
                .as_ref()
                .map(|f| f.slot_subs.clone())
                .unwrap_or_default();
            {
                let mut bus = self.bus.borrow_mut();
                for sub in old_subs {
                    self.subscribers.remove(&sub);
                    bus.unsubscribe(sub);
                }
            }
            let mut new_subs = Vec::with_capacity(new_tpl.slots.len());
            for slot_index in 0..new_tpl.slots.len() {
                let sub = self.alloc_sub();
                self.subscribers.insert(
                    sub,
                    crate::runtime::SubTarget::Slot {
                        instance,
                        fragment: frag_id,
                        slot_index,
                    },
                );
                new_subs.push(sub);
            }
            if let Some(Some(f)) = self.fragments.get_mut(frag_id) {
                f.slot_subs = new_subs;
                f.slot_cache = vec![crate::runtime::SlotCache::Empty; new_tpl.slots.len()];
                f.template = new_tpl.clone();
            }
            for slot_index in 0..new_tpl.slots.len() {
                self.update_slot(vm, instance, frag_id, slot_index, host);
            }
        } else if let Some(Some(f)) = self.fragments.get_mut(frag_id) {
            f.template = new_tpl.clone();
        }

        true
    }
}

const fn tier_rank(tier: ReloadTier) -> u8 {
    match tier {
        ReloadTier::Unchanged => 0,
        ReloadTier::StyleOnly => 1,
        ReloadTier::Template => 2,
        ReloadTier::Script => 3,
        ReloadTier::ErrorPreserved => 4,
    }
}
