//! Host-agnostic [`UiHost`] trait and all protocol types shared between `.sui` components,
//! React `.tsx` components, and any Rust or scripted UI engine (native GPU, web/WASM, TUI,
//! headless test runner).

use std::collections::BTreeMap;

/// Opaque handle to a retained node owned by a [`UiHost`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct HostNode(pub u64);

/// Opaque handle to a mounted component stylesheet owned by a [`UiHost`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct SheetId(pub u64);

/// Opaque handle identifying a registered event or shortcut callback inside [`crate::SuiRuntime`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct HandlerId(pub u64);

/// Opaque handle identifying a scheduled timer callback inside [`crate::SuiRuntime`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct TimerId(pub u64);

/// Opaque handle identifying a post-layout callback inside [`crate::SuiRuntime`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct LayoutCbId(pub u64);

/// Plain host-interchange value used for context values, host-component props, and embed props.
#[derive(Clone, Debug, PartialEq)]
pub enum HostValue {
    /// Null / `None` / `undefined`.
    Null,
    /// Boolean value.
    Bool(bool),
    /// 64-bit signed integer.
    Int(i64),
    /// 64-bit floating-point number.
    Float(f64),
    /// UTF-8 text string.
    Str(String),
    /// Reference to a [`HostNode`].
    Node(HostNode),
    /// Reference to a callback handler registered with the runtime.
    Handler(HandlerId),
    /// Ordered list of values.
    List(Vec<Self>),
    /// String-keyed map of values.
    Map(BTreeMap<String, Self>),
}

impl HostValue {
    /// Formats a value as a string suitable for DOM attributes or text, returning `None` for
    /// `Null` or `Bool(false)`.
    #[must_use]
    pub fn to_attr_string(&self) -> Option<String> {
        match self {
            Self::Null | Self::Bool(false) => None,
            Self::Bool(true) => Some("true".to_owned()),
            Self::Int(n) => Some(n.to_string()),
            Self::Float(f) => Some(f.to_string()),
            Self::Str(s) => Some(s.clone()),
            Self::Node(n) => Some(format!("node:{}", n.0)),
            Self::Handler(h) => Some(format!("handler:{}", h.0)),
            Self::List(_) | Self::Map(_) => Some(format!("{self:?}")),
        }
    }
}

/// Echo-proof input synchronization policy for controlled inputs (`bind:value` / React `value`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct InputSync {
    /// Optional debounce interval in milliseconds (`0` means immediate).
    pub debounce_ms: u32,
    /// When true, avoid clobbering the user's active IME composition or caret while focused if
    /// the incoming value matches the last echoed text.
    pub preserve_caret: bool,
}

/// Bitflags compiled from `on:<event>|stop|prevent|self|keep-focus|not-in-field|coalesce` so
/// the [`UiHost`] executes modifiers synchronously in Rust before invoking Python/JS.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct EventModifiers(pub u16);

impl EventModifiers {
    /// No modifiers set.
    pub const EMPTY: Self = Self(0);
    /// Call `stopPropagation()` synchronously in host.
    pub const STOP: Self = Self(1 << 0);
    /// Call `preventDefault()` synchronously in host.
    pub const PREVENT: Self = Self(1 << 1);
    /// Only fire when `event.target == current_node`.
    pub const SELF: Self = Self(1 << 2);
    /// Do not steal focus from the currently focused element (`data-preserve-focus`).
    pub const KEEP_FOCUS: Self = Self(1 << 3);
    /// Ignore the event when focus is inside a text input / editable field.
    pub const NOT_IN_FIELD: Self = Self(1 << 4);
    /// Coalesce high-frequency events (pointer move, scroll, wheel) to at most one per frame.
    pub const COALESCE: Self = Self(1 << 5);

    /// Whether all bits of `other` are set in `self`.
    #[inline]
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns the union of `self` and `other`.
    #[inline]
    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// Event subscription descriptor handed to [`UiHost::bind_event`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventSpec {
    /// Event name (e.g. `"click"`, `"keydown"`, `"input"`, `"change"`).
    pub event: String,
    /// Synchronous host-side modifier flags.
    pub modifiers: EventModifiers,
}

/// Keyboard shortcut claim registered via `@shortcut(...)` in `.sui`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortcutClaim {
    /// Key chord string (e.g. `"cmd+k"`, `"ctrl+shift+p"`).
    pub chord: String,
    /// Human-readable command label for command palettes / keybinding tables.
    pub label: String,
    /// Optional command category/group name.
    pub category: String,
    /// Optional activation condition (e.g. `"not-in-field"`).
    pub when: Option<String>,
}

/// Subtree retention hint (`retain="fragment"|"windowed"|"none"`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RetentionMode {
    /// Standard retained nodes with no special caching.
    #[default]
    None,
    /// Retain fragment structure across updates (`retain="fragment"`).
    Fragment,
    /// Retain only the visible viewport window (`retain="windowed"`).
    Windowed,
}

/// FLIP layout animation specification (`animate:flip={...}`).
#[derive(Clone, Debug, PartialEq)]
pub struct FlipSpec {
    /// Animation duration in milliseconds.
    pub duration_ms: f64,
    /// Optional easing curve name.
    pub easing: Option<String>,
}

/// Exit animation specification (`out:exit="fade"` / `out:exit:class="closing"`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitSpec {
    /// Preset name (e.g. `"fade"`) or CSS class to toggle while exiting.
    pub kind: String,
    /// Whether `kind` is a CSS class name (`out:exit:class="..."`) rather than a preset.
    pub is_class: bool,
    /// Exit duration in milliseconds.
    pub duration_ms: u32,
}

/// Top-layer presentation kind (`<#layer popover|modal|sheet|tooltip|menu>`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum LayerKind {
    /// Anchored popover.
    #[default]
    Popover,
    /// Blocking modal dialog.
    Modal,
    /// Slide-over sheet.
    Sheet,
    /// Non-interactive tooltip.
    Tooltip,
    /// Context or dropdown menu.
    Menu,
}

/// Top-layer dismissal behavior.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum LayerDismiss {
    /// Light dismiss on outside click or Escape.
    #[default]
    Light,
    /// Modal dismiss (Escape only, backdrop blocks clicks).
    Modal,
    /// Explicit programmatic dismiss only.
    None,
}

/// Top-layer focus management policy.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum LayerFocus {
    /// Move focus into the layer and restore prior focus when hidden.
    #[default]
    Restore,
    /// Move focus into the layer without restoring.
    Move,
    /// Keep focus on the triggering element.
    Keep,
}

/// Top-layer configuration handed to [`UiHost::show_layer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerSpec {
    /// Presentation kind.
    pub kind: LayerKind,
    /// Optional anchor node to position relative to.
    pub anchor: Option<HostNode>,
    /// Preferred side (`"top"`, `"bottom"`, `"left"`, `"right"`).
    pub side: Option<String>,
    /// Dismissal policy.
    pub dismiss: LayerDismiss,
    /// Optional focus-trap selector/mode.
    pub trap: Option<String>,
    /// Focus policy.
    pub focus: LayerFocus,
}

/// Drag-source directive specification (`use:drag={...}`).
#[derive(Clone, Debug, PartialEq)]
pub struct DragSpec {
    /// Arbitrary drag payload or type tag.
    pub data: HostValue,
}

/// Drop-target directive specification (`use:drop={...}`).
#[derive(Clone, Debug, PartialEq)]
pub struct DropSpec {
    /// Accepted types / options.
    pub options: HostValue,
}

/// Swipe-gesture directive specification (`use:swipe={...}`).
#[derive(Clone, Debug, PartialEq)]
pub struct SwipeSpec {
    /// Swipe configuration options.
    pub options: HostValue,
}

/// Virtualized list configuration handed to [`UiHost::set_vlist`].
#[derive(Clone, Debug, PartialEq)]
pub struct VListSpec {
    /// Total number of logical rows.
    pub total_count: usize,
    /// Fixed or estimated row stride in logical pixels.
    pub stride: f64,
    /// Number of extra rows to keep mounted above and below the viewport.
    pub overscan: usize,
    /// Optional pinned row index (e.g. keyboard cursor).
    pub pin: Option<usize>,
}

/// Retained 2D vector draw command emitted by `<#canvas>`.
#[derive(Clone, Debug, PartialEq)]
pub enum DrawCmd {
    /// Filled or stroked rectangle.
    Rect {
        /// Left coordinate.
        x: f64,
        /// Top coordinate.
        y: f64,
        /// Width.
        w: f64,
        /// Height.
        h: f64,
        /// Optional fill color/token.
        fill: Option<String>,
        /// Optional stroke color/token.
        stroke: Option<String>,
    },
    /// Polyline connecting `(x, y)` points.
    Polyline {
        /// Vertex coordinates.
        points: Vec<(f64, f64)>,
        /// Optional stroke color/token.
        stroke: Option<String>,
        /// Stroke width.
        width: f64,
    },
    /// SVG-style path data string.
    Path {
        /// Path commands (`d` attribute).
        d: String,
        /// Optional fill color/token.
        fill: Option<String>,
        /// Optional stroke color/token.
        stroke: Option<String>,
    },
    /// Text glyph run.
    Text {
        /// X coordinate.
        x: f64,
        /// Y coordinate.
        y: f64,
        /// Text string.
        text: String,
        /// Optional fill color/token.
        fill: Option<String>,
    },
    /// Hit-test region tagged with an identifier.
    Hit {
        /// Region identifier passed to `on:hit` / `on:hover`.
        id: String,
        /// Left coordinate.
        x: f64,
        /// Top coordinate.
        y: f64,
        /// Width.
        w: f64,
        /// Height.
        h: f64,
    },
}

/// Non-fatal component diagnostic reported to [`UiHost::report_error`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorDiagnostic {
    /// Source file path or virtual module name.
    pub file: String,
    /// 1-based line number, when known.
    pub line: Option<u32>,
    /// 1-based column number, when known.
    pub col: Option<u32>,
    /// Human-readable error message / traceback.
    pub message: String,
}

/// Host-agnostic UI engine interface implemented by any retained UI target.
///
/// Minimal hosts (headless `TestHost`, HTML SSR `HtmlHost`, ANSI TUI, web DOM) implement only
/// the core tree, patching, event, style/context, and scheduling methods (§1–§4, §6). Rich
/// GPU hosts implement §5 to accelerate FLIP, Top Layer, `<#vlist>`, `<#canvas>`, gestures,
/// and native host components.
pub trait UiHost {
    // ── 1. Retained tree primitives ──────────────────────────────────────────────────

    /// Allocates a new element node with tag name `tag`.
    fn create_element(&mut self, tag: &str) -> HostNode;
    /// Allocates a new text leaf node initialized with `text`.
    fn create_text(&mut self, text: &str) -> HostNode;
    /// Allocates an icon leaf node (`<i:name/>`).
    fn create_icon(&mut self, name: &str) -> HostNode;
    /// Appends `child` as the last child of `parent` (moving it if already mounted elsewhere).
    fn append(&mut self, parent: HostNode, child: HostNode);
    /// Inserts `child` into `parent` immediately before `before` (moving it if already mounted).
    fn insert_before(&mut self, parent: HostNode, child: HostNode, before: HostNode);
    /// Detaches and removes `node` from its parent.
    fn remove(&mut self, node: HostNode);

    /// Optional bulk-clone fast path: instantiates all static blueprint nodes of `template`,
    /// wires parent-child links, and mounts the template's blueprint roots into `parent`
    /// (before `before`, if any), returning one [`HostNode`] per `template.nodes[i]`.
    ///
    /// Hosts that return `None` (the default) automatically fall back to per-node
    /// `create_element`/`create_text`/`append` calls.
    fn clone_blueprint(
        &mut self,
        _template_id: u64,
        _template: &crate::template::CompiledTemplate,
        _parent: HostNode,
        _before: Option<HostNode>,
    ) -> Option<Vec<HostNode>> {
        None
    }

    // ── 2. Fine-grained leaf patches ─────────────────────────────────────────────────

    /// Replaces the text contents of a text node.
    fn set_text(&mut self, node: HostNode, text: &str);
    /// Sets or unsets (`None`) an attribute on `node`.
    fn set_attr(&mut self, node: HostNode, name: &str, value: Option<&str>);
    /// Adds (`on = true`) or removes (`on = false`) CSS class `class` on `node`.
    fn toggle_class(&mut self, node: HostNode, class: &str, on: bool);
    /// Sets or unsets (`None`) an inline CSS property or custom variable (`--*`) on `node`.
    fn set_style(&mut self, node: HostNode, prop: &str, value: Option<&str>);
    /// Echo-proof two-way value synchronization for controlled inputs.
    fn sync_input_value(&mut self, node: HostNode, value: &str, mode: InputSync);

    // ── 3. Events & shortcuts ────────────────────────────────────────────────────────

    /// Registers an event listener whose modifier flags execute synchronously in the host.
    fn bind_event(&mut self, node: HostNode, spec: EventSpec, handler: HandlerId);
    /// Registers a scoped keyboard shortcut claim on `scope_root`.
    fn bind_shortcut(&mut self, scope_root: HostNode, claim: ShortcutClaim, handler: HandlerId);
    /// Clears all keyboard shortcut claims anchored on `scope_root` (called on hot reload / unmount).
    fn clear_shortcuts(&mut self, _scope_root: HostNode) {}

    // ── 4. Scoped styles & context ───────────────────────────────────────────────────

    /// Mounts a component-scoped stylesheet and returns its handle for hot-swap replacement.
    fn mount_sheet(&mut self, scope: &str, css: &str) -> Result<SheetId, String>;
    /// Atomically replaces the CSS rules of a previously mounted stylesheet.
    fn replace_sheet(&mut self, id: SheetId, css: &str) -> Result<(), String>;
    /// Provides a context value anchored at `node` visible to all descendants.
    fn provide_context(&mut self, node: HostNode, key: &str, val: HostValue);
    /// Reads the nearest ancestor context value for `key` starting at `node`.
    fn read_context(&self, node: HostNode, key: &str) -> Option<HostValue>;

    // ── 5. Optional high-frequency native primitives ─────────────────────────────────

    /// Configures subtree retention policy (`retain="fragment"|"windowed"|"none"`).
    fn set_retention(&mut self, _node: HostNode, _mode: RetentionMode) {}
    /// Attaches or clears a FLIP layout animation on `node`.
    fn set_flip(&mut self, _node: HostNode, _spec: Option<FlipSpec>) {}
    /// Attaches or clears a shared-element glide key on `node` (`animate:glide`).
    fn set_glide(&mut self, _node: HostNode, _key: Option<&str>) {}
    /// Attaches or clears an exit animation on `node`.
    fn set_exit(&mut self, _node: HostNode, _spec: Option<ExitSpec>) {}
    /// Promotes `node` into the host's Top Layer with `spec`.
    fn show_layer(&mut self, _node: HostNode, _spec: LayerSpec) {}
    /// Removes `node` from the host's Top Layer.
    fn hide_layer(&mut self, _node: HostNode) {}
    /// Attaches or clears a drag-source directive on `node`.
    fn set_drag(&mut self, _node: HostNode, _spec: Option<DragSpec>) {}
    /// Attaches or clears a drop-target directive on `node`.
    fn set_drop(&mut self, _node: HostNode, _spec: Option<DropSpec>) {}
    /// Attaches or clears a swipe-gesture directive on `node`.
    fn set_swipe(&mut self, _node: HostNode, _spec: Option<SwipeSpec>) {}
    /// Enables or disables sticky-bottom auto-scroll on `node` (`use:follow`).
    fn set_follow(&mut self, _node: HostNode, _on: bool) {}
    /// Updates virtualized list window parameters on `node`.
    fn set_vlist(&mut self, _node: HostNode, _spec: VListSpec) {}
    /// Submits a retained 2D draw command list to a `<#canvas>` node.
    fn set_canvas(&mut self, _node: HostNode, _cmds: &[DrawCmd]) {}
    /// Mounts an opaque host-rendered leaf (`<#embed kind="..."/>`).
    fn mount_embed(&mut self, _node: HostNode, _kind: &str, _props: &[(&str, HostValue)]) {}
    /// Mounts a host-registered native component (e.g. `<kit.Button>`).
    fn mount_host_component(
        &mut self,
        _parent: HostNode,
        _name: &str,
        _props: &[(&str, HostValue)],
    ) -> Option<HostNode> {
        None
    }
    /// Patches props on a previously mounted native host component.
    fn patch_host_component(
        &mut self,
        _node: HostNode,
        _name: &str,
        _props: &[(&str, HostValue)],
    ) {
    }
    /// Reports a non-fatal component compilation or runtime error diagnostic.
    fn report_error(&mut self, _owner: HostNode, _diag: &ErrorDiagnostic) {}

    // ── 6. Lifecycle & scheduling ────────────────────────────────────────────────────

    /// Schedules a one-shot timer owned by `owner` (auto-cancelled on unmount).
    fn schedule_after(&mut self, owner: HostNode, ms: f64, cb: TimerId);
    /// Schedules a post-layout callback owned by `owner` (auto-cancelled on unmount).
    fn schedule_after_layout(&mut self, owner: HostNode, cb: LayoutCbId);
    /// Requests that the host invoke `SuiRuntime::flush_dirty` before the next frame.
    fn request_flush(&mut self);
}
