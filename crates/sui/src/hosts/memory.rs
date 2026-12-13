//! In-memory retained DOM [`TestHost`] / [`HtmlHost`] implementing [`UiHost`].
//!
//! Used for:
//! - Instant server-side rendering (`render_to_string` / `x2 --ssr`).
//! - Headless unit & integration testing (with surgical patch counters proving O(1) updates,
//!   synchronous event modifier enforcement, controlled input sync, and simulated `<#vlist>`
//!   viewport windowing).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;

use crate::host::{
    DragSpec, DrawCmd, DropSpec, ErrorDiagnostic, EventModifiers, EventSpec, ExitSpec, FlipSpec,
    HandlerId, HostNode, HostValue, InputSync, LayerSpec, LayoutCbId, RetentionMode, SheetId,
    ShortcutClaim, SwipeSpec, TimerId, UiHost, VListSpec,
};

/// Surgical mutation counters tracked by [`TestHost`] for verifying O(1) fine-grained updates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PatchCounters {
    /// Total `create_element` / `create_text` / `create_icon` calls.
    pub creates: u64,
    /// Total `remove` calls.
    pub removes: u64,
    /// Total `append` / `insert_before` calls moving an already-mounted node.
    pub moves: u64,
    /// Total `set_text` calls.
    pub set_text: u64,
    /// Total `set_attr` calls.
    pub set_attr: u64,
    /// Total `toggle_class` calls.
    pub toggle_class: u64,
    /// Total `set_style` calls.
    pub set_style: u64,
    /// Total `sync_input_value` calls.
    pub sync_input: u64,
    /// Total `mount_sheet` calls.
    pub sheet_mounts: u64,
    /// Total `replace_sheet` calls.
    pub sheet_replaces: u64,
}

/// Kind of node stored inside [`TestHost`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemNodeKind {
    /// Synthetic document root container.
    Root,
    /// HTML/SVG element.
    Element(String),
    /// Text leaf.
    Text(String),
    /// Icon leaf (`<i:name/>`).
    Icon(String),
    /// Host-registered native component.
    HostComponent(String),
}

/// Retained node record inside [`TestHost`].
#[derive(Clone, Debug)]
pub struct MemNode {
    /// Node handle.
    pub id: HostNode,
    /// Node kind.
    pub kind: MemNodeKind,
    /// Parent node, if currently attached.
    pub parent: Option<HostNode>,
    /// Ordered child handles.
    pub children: Vec<HostNode>,
    /// Active CSS classes (sorted for deterministic HTML output).
    pub classes: BTreeSet<String>,
    /// Attributes (sorted for deterministic HTML output).
    pub attrs: BTreeMap<String, String>,
    /// Inline styles and CSS custom variables (sorted).
    pub styles: BTreeMap<String, String>,
    /// Current controlled input value, if set via `sync_input_value`.
    pub input_value: Option<String>,
    /// Registered event listeners.
    pub events: Vec<(EventSpec, HandlerId)>,
    /// Scoped shortcuts anchored on this node.
    pub shortcuts: Vec<(ShortcutClaim, HandlerId)>,
    /// Provided context map anchored on this node.
    pub context: BTreeMap<String, HostValue>,
    /// Subtree retention mode.
    pub retention: RetentionMode,
    /// Optional FLIP spec.
    pub flip: Option<FlipSpec>,
    /// Optional glide key.
    pub glide: Option<String>,
    /// Optional exit transition spec.
    pub exit: Option<ExitSpec>,
    /// Active top-layer spec when shown.
    pub layer: Option<LayerSpec>,
    /// Optional drag directive.
    pub drag: Option<DragSpec>,
    /// Optional drop directive.
    pub drop: Option<DropSpec>,
    /// Optional swipe directive.
    pub swipe: Option<SwipeSpec>,
    /// Sticky-bottom scroll flag.
    pub follow: bool,
    /// Optional vlist spec.
    pub vlist: Option<VListSpec>,
    /// Retained 2D canvas commands.
    pub canvas_cmds: Vec<DrawCmd>,
    /// Optional opaque embed `(kind, props)`.
    pub embed: Option<(String, BTreeMap<String, HostValue>)>,
    /// Native host component props.
    pub host_props: BTreeMap<String, HostValue>,
}

/// Event dispatch outcome returned by [`TestHost::collect_handlers`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchedHandlers {
    /// Handler IDs to invoke in bubble order.
    pub handlers: Vec<HandlerId>,
    /// Whether `preventDefault` was triggered by a synchronous `|prevent` modifier.
    pub prevented: bool,
    /// Whether `stopPropagation` stopped bubbling.
    pub stopped: bool,
}

/// In-memory retained DOM tree implementing [`UiHost`].
#[derive(Clone, Debug)]
pub struct TestHost {
    next_node_id: u64,
    next_sheet_id: u64,
    root: HostNode,
    nodes: HashMap<HostNode, MemNode>,
    sheets: BTreeMap<SheetId, (String, String)>,
    timers: Vec<(HostNode, f64, TimerId)>,
    layout_cbs: Vec<(HostNode, LayoutCbId)>,
    errors: Vec<(HostNode, ErrorDiagnostic)>,
    flush_requested: bool,
    focused_in_field: bool,
    counters: PatchCounters,
}

/// Alias highlighting SSR usage (`x2 --ssr` / `x2.ui.render_to_string`).
pub type HtmlHost = TestHost;

impl Default for TestHost {
    fn default() -> Self {
        Self::new()
    }
}

impl TestHost {
    /// Creates a fresh empty in-memory host with root node `HostNode(0)`.
    #[must_use]
    pub fn new() -> Self {
        let root = HostNode(0);
        let mut nodes = HashMap::new();
        nodes.insert(root, Self::blank_node(root, MemNodeKind::Root));
        Self {
            next_node_id: 1,
            next_sheet_id: 1,
            root,
            nodes,
            sheets: BTreeMap::new(),
            timers: Vec::new(),
            layout_cbs: Vec::new(),
            errors: Vec::new(),
            flush_requested: false,
            focused_in_field: false,
            counters: PatchCounters::default(),
        }
    }

    fn blank_node(id: HostNode, kind: MemNodeKind) -> MemNode {
        MemNode {
            id,
            kind,
            parent: None,
            children: Vec::new(),
            classes: BTreeSet::new(),
            attrs: BTreeMap::new(),
            styles: BTreeMap::new(),
            input_value: None,
            events: Vec::new(),
            shortcuts: Vec::new(),
            context: BTreeMap::new(),
            retention: RetentionMode::None,
            flip: None,
            glide: None,
            exit: None,
            layer: None,
            drag: None,
            drop: None,
            swipe: None,
            follow: false,
            vlist: None,
            canvas_cmds: Vec::new(),
            embed: None,
            host_props: BTreeMap::new(),
        }
    }

    /// Root container node of this host.
    #[must_use]
    pub const fn root(&self) -> HostNode {
        self.root
    }

    /// Looks up a node by handle.
    #[must_use]
    pub fn node(&self, id: HostNode) -> Option<&MemNode> {
        self.nodes.get(&id)
    }

    /// Returns the child [`HostNode`] slice of `id` (empty if missing).
    #[must_use]
    pub fn children_of(&self, id: HostNode) -> &[HostNode] {
        self.nodes
            .get(&id)
            .map_or(&[], |n| n.children.as_slice())
    }

    /// Returns current patch counters.
    #[must_use]
    pub const fn counters(&self) -> PatchCounters {
        self.counters
    }

    /// Resets surgical patch counters to zero (useful before measuring a single reactive update).
    pub fn reset_counters(&mut self) {
        self.counters = PatchCounters::default();
    }

    /// Mounted component stylesheets `(scope, css)`.
    #[must_use]
    pub const fn sheets(&self) -> &BTreeMap<SheetId, (String, String)> {
        &self.sheets
    }

    /// Recorded component error diagnostics.
    #[must_use]
    pub fn errors(&self) -> &[(HostNode, ErrorDiagnostic)] {
        &self.errors
    }

    /// Clears recorded error diagnostics.
    pub fn clear_errors(&mut self) {
        self.errors.clear();
    }

    /// Returns whether `request_flush()` was called since the last clear.
    #[must_use]
    pub const fn take_flush_requested(&mut self) -> bool {
        core::mem::replace(&mut self.flush_requested, false)
    }

    /// Simulates whether focus is currently inside a text input (for `|not-in-field`).
    pub const fn set_focused_in_field(&mut self, in_field: bool) {
        self.focused_in_field = in_field;
    }

    /// Drains scheduled post-layout callbacks.
    pub fn drain_layout_callbacks(&mut self) -> Vec<LayoutCbId> {
        self.layout_cbs.drain(..).map(|(_, id)| id).collect()
    }

    /// Drains scheduled timers.
    pub fn drain_timers(&mut self) -> Vec<TimerId> {
        self.timers.drain(..).map(|(_, _, id)| id).collect()
    }

    /// Finds the first descendant element matching `tag` (depth-first).
    #[must_use]
    pub fn find_by_tag(&self, tag: &str) -> Option<HostNode> {
        self.find_in(self.root, &|n| {
            matches!(&n.kind, MemNodeKind::Element(t) if t == tag)
        })
    }

    /// Finds all descendant elements matching `tag` (depth-first).
    #[must_use]
    pub fn find_all_by_tag(&self, tag: &str) -> Vec<HostNode> {
        let mut out = Vec::new();
        self.collect_in(
            self.root,
            &|n| matches!(&n.kind, MemNodeKind::Element(t) if t == tag),
            &mut out,
        );
        out
    }

    /// Finds the first descendant element having CSS class `cls`.
    #[must_use]
    pub fn find_by_class(&self, cls: &str) -> Option<HostNode> {
        self.find_in(self.root, &|n| n.classes.contains(cls))
    }

    /// Finds the first descendant element having attribute `name == value`.
    #[must_use]
    pub fn find_by_attr(&self, name: &str, value: &str) -> Option<HostNode> {
        self.find_in(self.root, &|n| {
            n.attrs.get(name).map(String::as_str) == Some(value)
        })
    }

    fn find_in(&self, id: HostNode, pred: &dyn Fn(&MemNode) -> bool) -> Option<HostNode> {
        let node = self.nodes.get(&id)?;
        if id != self.root && pred(node) {
            return Some(id);
        }
        for &child in &node.children {
            if let Some(found) = self.find_in(child, pred) {
                return Some(found);
            }
        }
        None
    }

    fn collect_in(
        &self,
        id: HostNode,
        pred: &dyn Fn(&MemNode) -> bool,
        out: &mut Vec<HostNode>,
    ) {
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        if id != self.root && pred(node) {
            out.push(id);
        }
        for &child in &node.children {
            self.collect_in(child, pred, out);
        }
    }

    /// Resolves event handlers for `event` targeted at `target`, executing synchronous
    /// [`EventModifiers`] (`stop`, `prevent`, `self`, `not-in-field`) along the bubble chain.
    #[must_use]
    pub fn collect_handlers(&self, target: HostNode, event: &str) -> DispatchedHandlers {
        let mut handlers = Vec::new();
        let mut prevented = false;
        let mut stopped = false;

        let mut cur = Some(target);
        while let Some(id) = cur {
            let Some(node) = self.nodes.get(&id) else {
                break;
            };
            for (spec, handler_id) in &node.events {
                if spec.event != event {
                    continue;
                }
                if spec.modifiers.contains(EventModifiers::SELF) && id != target {
                    continue;
                }
                if spec.modifiers.contains(EventModifiers::NOT_IN_FIELD) && self.focused_in_field {
                    continue;
                }
                if spec.modifiers.contains(EventModifiers::PREVENT) {
                    prevented = true;
                }
                handlers.push(*handler_id);
                if spec.modifiers.contains(EventModifiers::STOP) {
                    stopped = true;
                }
            }
            if stopped {
                break;
            }
            cur = node.parent;
        }

        DispatchedHandlers {
            handlers,
            prevented,
            stopped,
        }
    }

    /// Collects shortcut handlers matching `chord` across the tree (honoring `when="not-in-field"`).
    #[must_use]
    pub fn collect_shortcuts(&self, chord: &str) -> Vec<HandlerId> {
        let mut out = Vec::new();
        self.collect_shortcuts_in(self.root, chord, &mut out);
        out
    }

    fn collect_shortcuts_in(&self, id: HostNode, chord: &str, out: &mut Vec<HandlerId>) {
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        for (claim, handler) in &node.shortcuts {
            if claim.chord == chord {
                if claim.when.as_deref() == Some("not-in-field") && self.focused_in_field {
                    continue;
                }
                out.push(*handler);
            }
        }
        for &child in &node.children {
            self.collect_shortcuts_in(child, chord, out);
        }
    }

    /// Serializes the retained tree under `root` to deterministic HTML.
    #[must_use]
    pub fn to_html(&self) -> String {
        let mut out = String::new();
        if let Some(root) = self.nodes.get(&self.root) {
            for &child in &root.children {
                self.write_html(child, &mut out);
            }
        }
        out
    }

    /// Serializes a single subtree `node` to deterministic HTML.
    #[must_use]
    pub fn node_html(&self, node: HostNode) -> String {
        let mut out = String::new();
        self.write_html(node, &mut out);
        out
    }

    fn write_html(&self, id: HostNode, out: &mut String) {
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        match &node.kind {
            MemNodeKind::Root => {
                for &child in &node.children {
                    self.write_html(child, out);
                }
            }
            MemNodeKind::Text(t) => escape_html(t, out),
            MemNodeKind::Icon(name) => {
                let _ = write!(out, "<i data-icon=\"");
                escape_attr(name, out);
                out.push_str("\"></i>");
            }
            MemNodeKind::HostComponent(name) => {
                let _ = write!(out, "<x-host data-component=\"");
                escape_attr(name, out);
                out.push('"');
                for (k, v) in &node.host_props {
                    if let Some(s) = v.to_attr_string() {
                        let _ = write!(out, " {k}=\"");
                        escape_attr(&s, out);
                        out.push('"');
                    }
                }
                out.push('>');
                for &child in &node.children {
                    self.write_html(child, out);
                }
                out.push_str("</x-host>");
            }
            MemNodeKind::Element(tag) => {
                let _ = write!(out, "<{tag}");
                if !node.classes.is_empty() {
                    out.push_str(" class=\"");
                    for (i, cls) in node.classes.iter().enumerate() {
                        if i > 0 {
                            out.push(' ');
                        }
                        escape_attr(cls, out);
                    }
                    out.push('"');
                }
                if !node.styles.is_empty() {
                    out.push_str(" style=\"");
                    for (i, (k, v)) in node.styles.iter().enumerate() {
                        if i > 0 {
                            out.push(';');
                        }
                        let _ = write!(out, "{k}:");
                        escape_attr(v, out);
                    }
                    out.push('"');
                }
                for (k, v) in &node.attrs {
                    let _ = write!(out, " {k}=\"");
                    escape_attr(v, out);
                    out.push('"');
                }
                if let Some(val) = &node.input_value
                    && !node.attrs.contains_key("value")
                {
                    out.push_str(" value=\"");
                    escape_attr(val, out);
                    out.push('"');
                }
                if is_void_html(tag) && node.children.is_empty() {
                    out.push_str("/>");
                } else {
                    out.push('>');
                    for &child in &node.children {
                        self.write_html(child, out);
                    }
                    let _ = write!(out, "</{tag}>");
                }
            }
        }
    }

    fn alloc_node(&mut self, kind: MemNodeKind) -> HostNode {
        let id = HostNode(self.next_node_id);
        self.next_node_id += 1;
        self.counters.creates += 1;
        self.nodes.insert(id, Self::blank_node(id, kind));
        id
    }

    fn detach_from_parent(&mut self, child: HostNode) -> bool {
        let old_parent = self.nodes.get(&child).and_then(|n| n.parent);
        if let Some(p) = old_parent {
            if let Some(parent_node) = self.nodes.get_mut(&p)
                && let Some(pos) = parent_node.children.iter().position(|&c| c == child)
            {
                parent_node.children.remove(pos);
            }
            if let Some(child_node) = self.nodes.get_mut(&child) {
                child_node.parent = None;
            }
            return true;
        }
        false
    }
}

impl UiHost for TestHost {
    fn create_element(&mut self, tag: &str) -> HostNode {
        self.alloc_node(MemNodeKind::Element(tag.to_owned()))
    }

    fn create_text(&mut self, text: &str) -> HostNode {
        self.alloc_node(MemNodeKind::Text(text.to_owned()))
    }

    fn create_icon(&mut self, name: &str) -> HostNode {
        self.alloc_node(MemNodeKind::Icon(name.to_owned()))
    }

    fn append(&mut self, parent: HostNode, child: HostNode) {
        let was_mounted = self.detach_from_parent(child);
        if was_mounted {
            self.counters.moves += 1;
        }
        if let Some(p) = self.nodes.get_mut(&parent) {
            p.children.push(child);
        }
        if let Some(c) = self.nodes.get_mut(&child) {
            c.parent = Some(parent);
        }
    }

    fn insert_before(&mut self, parent: HostNode, child: HostNode, before: HostNode) {
        let was_mounted = self.detach_from_parent(child);
        if was_mounted {
            self.counters.moves += 1;
        }
        if let Some(p) = self.nodes.get_mut(&parent) {
            if let Some(pos) = p.children.iter().position(|&c| c == before) {
                p.children.insert(pos, child);
            } else {
                p.children.push(child);
            }
        }
        if let Some(c) = self.nodes.get_mut(&child) {
            c.parent = Some(parent);
        }
    }

    fn remove(&mut self, node: HostNode) {
        self.detach_from_parent(node);
        self.counters.removes += 1;
        self.timers.retain(|(owner, _, _)| *owner != node);
        self.layout_cbs.retain(|(owner, _)| *owner != node);
    }

    fn set_text(&mut self, node: HostNode, text: &str) {
        if let Some(n) = self.nodes.get_mut(&node) {
            if let MemNodeKind::Text(ref mut cur) = n.kind {
                if cur == text {
                    return;
                }
                cur.clear();
                cur.push_str(text);
            } else if let MemNodeKind::Icon(ref mut cur) = n.kind {
                if cur == text {
                    return;
                }
                cur.clear();
                cur.push_str(text);
            }
            self.counters.set_text += 1;
        }
    }

    fn set_attr(&mut self, node: HostNode, name: &str, value: Option<&str>) {
        if let Some(n) = self.nodes.get_mut(&node) {
            if name == "class" {
                n.classes.clear();
                if let Some(v) = value {
                    for cls in v.split_whitespace() {
                        n.classes.insert(cls.to_owned());
                    }
                }
                self.counters.set_attr += 1;
                return;
            }
            match value {
                Some(v) => {
                    if n.attrs.get(name).map(String::as_str) == Some(v) {
                        return;
                    }
                    n.attrs.insert(name.to_owned(), v.to_owned());
                }
                None => {
                    if n.attrs.remove(name).is_none() {
                        return;
                    }
                }
            }
            self.counters.set_attr += 1;
        }
    }

    fn toggle_class(&mut self, node: HostNode, class: &str, on: bool) {
        if let Some(n) = self.nodes.get_mut(&node) {
            let changed = if on {
                n.classes.insert(class.to_owned())
            } else {
                n.classes.remove(class)
            };
            if changed {
                self.counters.toggle_class += 1;
            }
        }
    }

    fn set_style(&mut self, node: HostNode, prop: &str, value: Option<&str>) {
        if let Some(n) = self.nodes.get_mut(&node) {
            match value {
                Some(v) => {
                    if n.styles.get(prop).map(String::as_str) == Some(v) {
                        return;
                    }
                    n.styles.insert(prop.to_owned(), v.to_owned());
                }
                None => {
                    if n.styles.remove(prop).is_none() {
                        return;
                    }
                }
            }
            self.counters.set_style += 1;
        }
    }

    fn sync_input_value(&mut self, node: HostNode, value: &str, _mode: InputSync) {
        if let Some(n) = self.nodes.get_mut(&node) {
            if n.input_value.as_deref() == Some(value) {
                return;
            }
            n.input_value = Some(value.to_owned());
            self.counters.sync_input += 1;
        }
    }

    fn bind_event(&mut self, node: HostNode, spec: EventSpec, handler: HandlerId) {
        if let Some(n) = self.nodes.get_mut(&node) {
            if let Some(existing) = n.events.iter_mut().find(|(s, _)| s.event == spec.event) {
                *existing = (spec, handler);
            } else {
                n.events.push((spec, handler));
            }
        }
    }

    fn bind_shortcut(&mut self, scope_root: HostNode, claim: ShortcutClaim, handler: HandlerId) {
        if let Some(n) = self.nodes.get_mut(&scope_root) {
            n.shortcuts.push((claim, handler));
        }
    }

    fn clear_shortcuts(&mut self, scope_root: HostNode) {
        if let Some(n) = self.nodes.get_mut(&scope_root) {
            n.shortcuts.clear();
        }
    }

    fn mount_sheet(&mut self, scope: &str, css: &str) -> Result<SheetId, String> {
        let id = SheetId(self.next_sheet_id);
        self.next_sheet_id += 1;
        self.sheets
            .insert(id, (scope.to_owned(), css.to_owned()));
        self.counters.sheet_mounts += 1;
        Ok(id)
    }

    fn replace_sheet(&mut self, id: SheetId, css: &str) -> Result<(), String> {
        let Some(entry) = self.sheets.get_mut(&id) else {
            return Err(format!("unknown sheet id {}", id.0));
        };
        entry.1 = css.to_owned();
        self.counters.sheet_replaces += 1;
        Ok(())
    }

    fn provide_context(&mut self, node: HostNode, key: &str, val: HostValue) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.context.insert(key.to_owned(), val);
        }
    }

    fn read_context(&self, node: HostNode, key: &str) -> Option<HostValue> {
        let mut cur = Some(node);
        while let Some(id) = cur {
            let n = self.nodes.get(&id)?;
            if let Some(val) = n.context.get(key) {
                return Some(val.clone());
            }
            cur = n.parent;
        }
        None
    }

    fn set_retention(&mut self, node: HostNode, mode: RetentionMode) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.retention = mode;
        }
    }

    fn set_flip(&mut self, node: HostNode, spec: Option<FlipSpec>) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.flip = spec;
        }
    }

    fn set_glide(&mut self, node: HostNode, key: Option<&str>) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.glide = key.map(ToOwned::to_owned);
        }
    }

    fn set_exit(&mut self, node: HostNode, spec: Option<ExitSpec>) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.exit = spec;
        }
    }

    fn show_layer(&mut self, node: HostNode, spec: LayerSpec) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.layer = Some(spec);
        }
    }

    fn hide_layer(&mut self, node: HostNode) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.layer = None;
        }
    }

    fn set_drag(&mut self, node: HostNode, spec: Option<DragSpec>) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.drag = spec;
        }
    }

    fn set_drop(&mut self, node: HostNode, spec: Option<DropSpec>) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.drop = spec;
        }
    }

    fn set_swipe(&mut self, node: HostNode, spec: Option<SwipeSpec>) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.swipe = spec;
        }
    }

    fn set_follow(&mut self, node: HostNode, on: bool) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.follow = on;
        }
    }

    fn set_vlist(&mut self, node: HostNode, spec: VListSpec) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.vlist = Some(spec);
        }
    }

    fn set_canvas(&mut self, node: HostNode, cmds: &[DrawCmd]) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.canvas_cmds = cmds.to_vec();
        }
    }

    fn mount_embed(&mut self, node: HostNode, kind: &str, props: &[(&str, HostValue)]) {
        if let Some(n) = self.nodes.get_mut(&node) {
            let map = props
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect();
            n.embed = Some((kind.to_owned(), map));
        }
    }

    fn mount_host_component(
        &mut self,
        parent: HostNode,
        name: &str,
        props: &[(&str, HostValue)],
    ) -> Option<HostNode> {
        let id = self.alloc_node(MemNodeKind::HostComponent(name.to_owned()));
        if let Some(n) = self.nodes.get_mut(&id) {
            for (k, v) in props {
                n.host_props.insert((*k).to_owned(), v.clone());
            }
        }
        self.append(parent, id);
        Some(id)
    }

    fn patch_host_component(
        &mut self,
        node: HostNode,
        _name: &str,
        props: &[(&str, HostValue)],
    ) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.host_props.clear();
            for (k, v) in props {
                n.host_props.insert((*k).to_owned(), v.clone());
            }
            self.counters.set_attr += 1;
        }
    }

    fn report_error(&mut self, owner: HostNode, diag: &ErrorDiagnostic) {
        self.errors.push((owner, diag.clone()));
    }

    fn schedule_after(&mut self, owner: HostNode, ms: f64, cb: TimerId) {
        self.timers.push((owner, ms, cb));
    }

    fn schedule_after_layout(&mut self, owner: HostNode, cb: LayoutCbId) {
        self.layout_cbs.push((owner, cb));
    }

    fn request_flush(&mut self) {
        self.flush_requested = true;
    }
}

fn is_void_html(tag: &str) -> bool {
    matches!(
        tag,
        "area" | "base" | "br" | "col" | "embed" | "hr" | "img" | "input" | "link" | "meta" | "wbr"
    )
}

fn escape_html(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn escape_attr(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}
