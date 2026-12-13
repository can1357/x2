//! Browser DOM [`UiHost`] implementation for `x2-browser` (WASM/Emscripten).
//!
//! Mirrors tree state, event modifier specs, shortcuts, and context locally in [`TestHost`]
//! while recording every DOM mutation into a compact JSON op buffer drained synchronously by
//! `x2-ui-host.mjs` after each mount, event dispatch, or hot reload.

use std::collections::HashMap;
use std::fmt::Write as _;

use sui::template::{BlueprintKind, CompiledTemplate, NodeRef};
use sui::{
    DragSpec, DrawCmd, DropSpec, ErrorDiagnostic, EventModifiers, EventSpec, ExitSpec, FlipSpec,
    HandlerId, HostNode, HostValue, InputSync, LayerSpec, LayoutCbId, PatchCounters,
    RetentionMode, SheetId, ShortcutClaim, SwipeSpec, TestHost, TimerId, UiHost, VListSpec,
};

/// Browser DOM host backing `x2-browser` UI sessions.
pub struct DomHost {
    mirror: TestHost,
    ops: Vec<String>,
    templates: HashMap<u64, u32>,
    next_tpl_id: u32,
}

impl Default for DomHost {
    fn default() -> Self {
        Self::new()
    }
}

impl DomHost {
    /// Creates a new [`DomHost`] with root container [`HostNode(1)`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            mirror: TestHost::new(),
            ops: Vec::new(),
            templates: HashMap::new(),
            next_tpl_id: 1,
        }
    }

    /// Root container node handle (bound to the browser mount element `#app`).
    #[must_use]
    pub const fn root(&self) -> HostNode {
        self.mirror.root()
    }

    /// Returns cumulative surgical patch counters.
    #[must_use]
    pub const fn counters(&self) -> PatchCounters {
        self.mirror.counters()
    }

    /// Collects event handlers matching `(target, event)` using synchronous modifier semantics.
    #[must_use]
    pub fn collect_handlers(&self, target: HostNode, event: &str) -> Vec<HandlerId> {
        self.mirror.collect_handlers(target, event).handlers
    }

    /// Collects shortcut handlers bound to `chord`.
    #[must_use]
    pub fn collect_shortcuts(&self, chord: &str) -> Vec<HandlerId> {
        self.mirror.collect_shortcuts(chord)
    }

    /// Renders the current mirrored tree as HTML (useful for headless verification & SSR checks).
    #[must_use]
    pub fn to_html(&self) -> String {
        self.mirror.to_html()
    }

    /// Drains all queued DOM mutation ops into a JSON array string (`[...]`).
    pub fn drain_ops_json(&mut self) -> String {
        let mut out = String::from("[");
        for (i, op) in self.ops.drain(..).enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&op);
        }
        out.push(']');
        out
    }
}

/// JSON-escapes a UTF-8 string including surrounding double quotes.
pub fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl UiHost for DomHost {
    fn create_element(&mut self, tag: &str) -> HostNode {
        let id = self.mirror.create_element(tag);
        self.ops
            .push(format!("[\"el\",{},{}]", id.0, json_str(tag)));
        id
    }

    fn create_text(&mut self, text: &str) -> HostNode {
        let id = self.mirror.create_text(text);
        self.ops
            .push(format!("[\"txt\",{},{}]", id.0, json_str(text)));
        id
    }

    fn create_icon(&mut self, name: &str) -> HostNode {
        let id = self.mirror.create_icon(name);
        self.ops
            .push(format!("[\"icon\",{},{}]", id.0, json_str(name)));
        id
    }

    fn append(&mut self, parent: HostNode, child: HostNode) {
        self.mirror.append(parent, child);
        self.ops.push(format!("[\"append\",{},{}]", parent.0, child.0));
    }

    fn insert_before(&mut self, parent: HostNode, child: HostNode, before: HostNode) {
        self.mirror.insert_before(parent, child, before);
        self.ops.push(format!(
            "[\"before\",{},{},{}]",
            parent.0, child.0, before.0
        ));
    }

    fn remove(&mut self, node: HostNode) {
        self.mirror.remove(node);
        self.ops.push(format!("[\"rm\",{}]", node.0));
    }

    fn clone_blueprint(
        &mut self,
        template_hash: u64,
        template: &CompiledTemplate,
        parent: HostNode,
        before: Option<HostNode>,
    ) -> Option<Vec<HostNode>> {
        let n = template.nodes.len();
        if n == 0 {
            return Some(Vec::new());
        }

        let tpl_id = if let Some(&id) = self.templates.get(&template_hash) {
            id
        } else {
            let id = self.next_tpl_id;
            self.next_tpl_id += 1;
            self.templates.insert(template_hash, id);

            // Emit compact one-time blueprint registration:
            // ["tpl", tplId, [[kind, tagOrText, classes, attrs, part, children], ...], [rootIdx, ...]]
            let mut spec = String::with_capacity(256);
            let _ = write!(spec, "[\"tpl\",{id},[");
            for (i, bp) in template.nodes.iter().enumerate() {
                if i > 0 {
                    spec.push(',');
                }
                let (k, text) = match &bp.kind {
                    BlueprintKind::Element(t) => (0u8, t.as_str()),
                    BlueprintKind::Text(t) => (1u8, t.as_str()),
                    BlueprintKind::Icon(name) => (2u8, name.as_str()),
                };
                let _ = write!(spec, "[{k},{},[", json_str(text));
                for (ci, cls) in bp.static_classes.iter().enumerate() {
                    if ci > 0 {
                        spec.push(',');
                    }
                    spec.push_str(&json_str(cls));
                }
                spec.push_str("],[");
                for (ai, (ak, av)) in bp.static_attrs.iter().enumerate() {
                    if ai > 0 {
                        spec.push(',');
                    }
                    let _ = write!(spec, "[{},{}]", json_str(ak), json_str(av));
                }
                spec.push_str("],");
                match &bp.part {
                    Some(p) => spec.push_str(&json_str(p)),
                    None => spec.push_str("null"),
                }
                spec.push_str(",[");
                let mut first_ch = true;
                for &ch in &bp.children {
                    if let NodeRef::Blueprint(cid) = ch {
                        if !first_ch {
                            spec.push(',');
                        }
                        first_ch = false;
                        let _ = write!(spec, "{cid}");
                    }
                }
                spec.push_str("]]");
            }
            spec.push_str("],[");
            let mut first_r = true;
            for &r in &template.roots {
                if let NodeRef::Blueprint(nid) = r {
                    if !first_r {
                        spec.push(',');
                    }
                    first_r = false;
                    let _ = write!(spec, "{nid}");
                }
            }
            spec.push_str("]]");
            self.ops.push(spec);
            id
        };

        // Populate `self.mirror` with the exact same static tree (IDs are strictly contiguous).
        let mut nodes = Vec::with_capacity(n);
        for bp in &template.nodes {
            let hn = match &bp.kind {
                BlueprintKind::Element(tag) => self.mirror.create_element(tag),
                BlueprintKind::Text(txt) => self.mirror.create_text(txt),
                BlueprintKind::Icon(name) => self.mirror.create_icon(name),
            };
            for cls in &bp.static_classes {
                self.mirror.toggle_class(hn, cls, true);
            }
            for (k, v) in &bp.static_attrs {
                self.mirror.set_attr(hn, k, Some(v));
            }
            if let Some(part) = &bp.part {
                self.mirror.set_attr(hn, "part", Some(part));
            }
            if bp.retain != RetentionMode::None {
                self.mirror.set_retention(hn, bp.retain);
            }
            nodes.push(hn);
        }
        for (i, bp) in template.nodes.iter().enumerate() {
            let p = nodes[i];
            for &ch in &bp.children {
                if let NodeRef::Blueprint(cid) = ch {
                    self.mirror.append(p, nodes[cid as usize]);
                }
            }
        }
        for &r in &template.roots {
            if let NodeRef::Blueprint(nid) = r {
                if let Some(b) = before {
                    self.mirror.insert_before(parent, nodes[nid as usize], b);
                } else {
                    self.mirror.append(parent, nodes[nid as usize]);
                }
            }
        }

        let base_id = nodes[0].0;
        if let Some(b) = before {
            self.ops.push(format!(
                "[\"clone\",{tpl_id},{base_id},{},{}]",
                parent.0, b.0
            ));
        } else {
            self.ops
                .push(format!("[\"clone\",{tpl_id},{base_id},{}]", parent.0));
        }
        Some(nodes)
    }

    fn set_text(&mut self, node: HostNode, text: &str) {
        self.mirror.set_text(node, text);
        self.ops
            .push(format!("[\"setText\",{},{}]", node.0, json_str(text)));
    }

    fn set_attr(&mut self, node: HostNode, name: &str, value: Option<&str>) {
        self.mirror.set_attr(node, name, value);
        let val = value.map_or_else(|| "null".to_owned(), json_str);
        self.ops
            .push(format!("[\"attr\",{},{},{}]", node.0, json_str(name), val));
    }

    fn toggle_class(&mut self, node: HostNode, class: &str, on: bool) {
        self.mirror.toggle_class(node, class, on);
        self.ops.push(format!(
            "[\"cls\",{},{},{}]",
            node.0,
            json_str(class),
            if on { "true" } else { "false" }
        ));
    }

    fn set_style(&mut self, node: HostNode, prop: &str, value: Option<&str>) {
        self.mirror.set_style(node, prop, value);
        let val = value.map_or_else(|| "null".to_owned(), json_str);
        self.ops
            .push(format!("[\"style\",{},{},{}]", node.0, json_str(prop), val));
    }

    fn sync_input_value(&mut self, node: HostNode, value: &str, mode: InputSync) {
        self.mirror.sync_input_value(node, value, mode);
        self.ops
            .push(format!("[\"input\",{},{}]", node.0, json_str(value)));
    }

    fn bind_event(&mut self, node: HostNode, spec: EventSpec, handler: HandlerId) {
        let stop = spec.modifiers.contains(EventModifiers::STOP);
        let prevent = spec.modifiers.contains(EventModifiers::PREVENT);
        let self_only = spec.modifiers.contains(EventModifiers::SELF);
        let not_in_field = spec.modifiers.contains(EventModifiers::NOT_IN_FIELD);
        let ev = spec.event.clone();
        self.mirror.bind_event(node, spec, handler);
        self.ops.push(format!(
            "[\"ev\",{},{},{},{},{},{}]",
            node.0,
            json_str(&ev),
            stop,
            prevent,
            self_only,
            not_in_field
        ));
    }

    fn bind_shortcut(&mut self, scope_root: HostNode, claim: ShortcutClaim, handler: HandlerId) {
        let chord = claim.chord.clone();
        let label = claim.label.clone();
        self.mirror.bind_shortcut(scope_root, claim, handler);
        self.ops.push(format!(
            "[\"shortcut\",{},{}]",
            json_str(&chord),
            json_str(&label)
        ));
    }

    fn clear_shortcuts(&mut self, scope_root: HostNode) {
        self.mirror.clear_shortcuts(scope_root);
        self.ops.push("[\"clearShortcuts\"]".to_owned());
    }

    fn mount_sheet(&mut self, scope: &str, css: &str) -> Result<SheetId, String> {
        let id = self.mirror.mount_sheet(scope, css)?;
        self.ops.push(format!(
            "[\"sheet\",{},{},{}]",
            id.0,
            json_str(scope),
            json_str(css)
        ));
        Ok(id)
    }

    fn replace_sheet(&mut self, id: SheetId, css: &str) -> Result<(), String> {
        self.mirror.replace_sheet(id, css)?;
        self.ops
            .push(format!("[\"replaceSheet\",{},{}]", id.0, json_str(css)));
        Ok(())
    }

    fn provide_context(&mut self, node: HostNode, key: &str, val: HostValue) {
        self.mirror.provide_context(node, key, val);
    }

    fn read_context(&self, node: HostNode, key: &str) -> Option<HostValue> {
        self.mirror.read_context(node, key)
    }

    fn set_retention(&mut self, node: HostNode, mode: RetentionMode) {
        self.mirror.set_retention(node, mode);
    }

    fn set_flip(&mut self, node: HostNode, spec: Option<FlipSpec>) {
        let ms = spec
            .as_ref()
            .map_or_else(|| "null".to_owned(), |s| format!("{}", s.duration_ms));
        self.mirror.set_flip(node, spec);
        self.ops.push(format!("[\"flip\",{},{}]", node.0, ms));
    }

    fn set_glide(&mut self, node: HostNode, key: Option<&str>) {
        self.mirror.set_glide(node, key);
    }

    fn set_exit(&mut self, node: HostNode, spec: Option<ExitSpec>) {
        let kind = spec
            .as_ref()
            .map_or_else(|| "null".to_owned(), |s| json_str(&s.kind));
        self.mirror.set_exit(node, spec);
        self.ops.push(format!("[\"exit\",{},{}]", node.0, kind));
    }

    fn show_layer(&mut self, node: HostNode, spec: LayerSpec) {
        let kind = format!("{:?}", spec.kind);
        self.mirror.show_layer(node, spec);
        self.ops
            .push(format!("[\"layer\",{},true,{}]", node.0, json_str(&kind)));
    }

    fn hide_layer(&mut self, node: HostNode) {
        self.mirror.hide_layer(node);
        self.ops.push(format!("[\"layer\",{},false,\"\"]", node.0));
    }

    fn set_drag(&mut self, node: HostNode, spec: Option<DragSpec>) {
        self.mirror.set_drag(node, spec);
    }

    fn set_drop(&mut self, node: HostNode, spec: Option<DropSpec>) {
        self.mirror.set_drop(node, spec);
    }

    fn set_swipe(&mut self, node: HostNode, spec: Option<SwipeSpec>) {
        self.mirror.set_swipe(node, spec);
    }

    fn set_follow(&mut self, node: HostNode, on: bool) {
        self.mirror.set_follow(node, on);
    }

    fn set_vlist(&mut self, node: HostNode, spec: VListSpec) {
        self.mirror.set_vlist(node, spec);
    }

    fn set_canvas(&mut self, node: HostNode, cmds: &[DrawCmd]) {
        self.mirror.set_canvas(node, cmds);
    }

    fn mount_embed(&mut self, node: HostNode, kind: &str, props: &[(&str, HostValue)]) {
        self.mirror.mount_embed(node, kind, props);
    }

    fn request_flush(&mut self) {
        self.mirror.request_flush();
    }

    fn schedule_after(&mut self, owner: HostNode, ms: f64, cb: TimerId) {
        self.mirror.schedule_after(owner, ms, cb);
    }

    fn schedule_after_layout(&mut self, owner: HostNode, cb: LayoutCbId) {
        self.mirror.schedule_after_layout(owner, cb);
    }

    fn report_error(&mut self, node: HostNode, err: &ErrorDiagnostic) {
        let msg = format!("{}:{}: {}", err.file, err.line.unwrap_or(1), err.message);
        self.mirror.report_error(node, err);
        self.ops
            .push(format!("[\"err\",{},{}]", node.0, json_str(&msg)));
    }
}
