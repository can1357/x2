//! Compiled native IR for `.sui` components and deterministic binary serialization.
//!
//! Defines [`CompiledSui`], [`CompiledTemplate`], [`BlueprintNode`], [`PatchSlot`],
//! [`ControlBlock`], [`DirectiveSpec`], and [`StyleAsset`], plus `to_bytes` / `from_bytes`
//! for build-time baking.

use std::collections::BTreeMap;

use crate::ast::ScriptLang;
use crate::host::{EventModifiers, RetentionMode};

/// Magic header and version for serialized [`CompiledSui`] blobs.
const MAGIC: [u8; 4] = *b"SUI1";

/// Child reference inside a [`CompiledTemplate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NodeRef {
    /// Static or patched blueprint node (`CompiledTemplate::nodes[id]`).
    Blueprint(u32),
    /// Dynamic control-flow / structural / component block (`CompiledTemplate::blocks[id]`).
    Block(u32),
}

/// Static blueprint node kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlueprintKind {
    /// HTML/SVG element (`div`, `span`, `input`, ...).
    Element(String),
    /// Text leaf (may be static or updated by a [`PatchKind::Text`] slot).
    Text(String),
    /// Icon leaf (`<i:name/>` or dynamic `<i:{expr}/>`).
    Icon(String),
}

/// Static node in a [`CompiledTemplate`] blueprint tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlueprintNode {
    /// Element, text, or icon kind.
    pub kind: BlueprintKind,
    /// Static CSS classes split from `class="..."`.
    pub static_classes: Vec<String>,
    /// Static attributes `(name, value)` excluding `class`, `key-scope`, `retain`, `part`.
    pub static_attrs: Vec<(String, String)>,
    /// Optional `part="..."` name for `::part(...)` styling.
    pub part: Option<String>,
    /// Optional `key-scope="..."` name enabling cross-parent keyed node transfer!
    pub key_scope: Option<String>,
    /// Subtree retention hint (`retain="fragment"|"windowed"|"none"`).
    pub retain: RetentionMode,
    /// Ordered child references.
    pub children: Vec<NodeRef>,
}

/// What a [`PatchSlot`] writes on its target [`BlueprintNode`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatchKind {
    /// Replaces text node contents (with optional Python format spec).
    Text {
        /// Optional Python format specifier (e.g. `".1f"`).
        format_spec: Option<String>,
    },
    /// Sets or unsets a DOM attribute.
    Attr(String),
    /// Toggles a boolean CSS class.
    ClassToggle(String),
    /// Sets or unsets an inline CSS property or custom variable (`--*`).
    StyleProp(String),
    /// Echo-proof controlled input value sync (`bind:value`).
    BindValue {
        /// Debounce duration in milliseconds.
        debounce_ms: u32,
    },
    /// Dynamic icon name (`<i:{expr}/>`).
    IconName,
}

/// A compiled expression string paired with metadata for automatic `MemoNode` detection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledExpr {
    /// Expression source text (Python or JS/TS according to component script language).
    pub source: String,
    /// 1-based line number in the `.sui` file.
    pub line: u32,
    /// True when the expression invokes a user function call (candidate for `MemoNode`).
    pub has_call: bool,
}

/// Fine-grained reactive binding targeting one [`BlueprintNode`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchSlot {
    /// Index into `CompiledTemplate::nodes`.
    pub target_node: u32,
    /// Which leaf property this slot patches.
    pub kind: PatchKind,
    /// Expression evaluated to produce the new value.
    pub expr: CompiledExpr,
}

/// Native directive bound to a [`BlueprintNode`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirectiveKind {
    /// `on:event[|modifiers]={handler}`.
    Event {
        /// Event name.
        event: String,
        /// Synchronous host modifiers.
        modifiers: EventModifiers,
        /// Handler expression.
        handler: CompiledExpr,
    },
    /// Two-way `bind:value` input write-back target variable name.
    BindValueWrite {
        /// Target variable/attribute expression to assign on input event.
        target: String,
        /// Debounce duration in milliseconds.
        debounce_ms: u32,
    },
    /// `ref={var}` / `bind:this={var}` node handle assignment.
    Ref {
        /// Target variable/ref expression.
        target: String,
    },
    /// `animate:flip={opts}`.
    Flip(CompiledExpr),
    /// `animate:glide={key}`.
    Glide(CompiledExpr),
    /// `out:exit` / `out:exit:class`.
    Exit {
        /// True when `:class` variant.
        is_class: bool,
        /// Static value or expression.
        value: String,
        /// True when dynamic expression.
        is_expr: bool,
    },
    /// `use:drag={opts}`.
    Drag(Option<CompiledExpr>),
    /// `use:drop={opts}`.
    Drop(Option<CompiledExpr>),
    /// `use:swipe={opts}`.
    Swipe(Option<CompiledExpr>),
    /// `use:follow={bool}`.
    Follow(Option<CompiledExpr>),
    /// `use:preserve-focus`.
    PreserveFocus,
}

/// Directive attached to a specific [`BlueprintNode`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectiveSpec {
    /// Index into `CompiledTemplate::nodes`.
    pub target_node: u32,
    /// Directive details.
    pub kind: DirectiveKind,
}

/// Prop passed to a child component or native host component.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PropSpec {
    /// Static string prop.
    Static {
        /// Prop name.
        name: String,
        /// Static value.
        value: String,
    },
    /// Dynamic expression prop.
    Dynamic {
        /// Prop name.
        name: String,
        /// Dynamic expression.
        expr: CompiledExpr,
    },
    /// Event callback prop (`on:click={fn}` on a component).
    Event {
        /// Event name.
        event: String,
        /// Handler expression.
        handler: CompiledExpr,
    },
}

/// Dynamic control-flow, structural primitive, or component block inside a [`CompiledTemplate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlBlock {
    /// `{#if cond}...{:elif ...}...{:else}...{/if}`.
    If {
        /// `(condition, branch_template)` pairs.
        branches: Vec<(CompiledExpr, CompiledTemplate)>,
        /// Optional `{:else}` template.
        else_template: Option<CompiledTemplate>,
    },
    /// `{#match expr}{:case pat}...{/match}`.
    Match {
        /// Subject expression.
        subject: CompiledExpr,
        /// `(pattern_expr_or_wildcard, branch_template)` pairs (`None` = `_` wildcard).
        cases: Vec<(Option<CompiledExpr>, CompiledTemplate)>,
    },
    /// `{#each iter as item[, idx] [(key)]}...{:empty}...{/each}`.
    Each {
        /// Iterable expression.
        iterable: CompiledExpr,
        /// Item binding name.
        item_var: String,
        /// Optional index binding name.
        index_var: Option<String>,
        /// Optional key expression.
        key_expr: Option<CompiledExpr>,
        /// Per-item body template.
        body: CompiledTemplate,
        /// Optional `{:empty}` fallback template.
        empty: Option<CompiledTemplate>,
    },
    /// `{#memo (k1, k2)}...{/memo}`.
    Memo {
        /// Memo key expression.
        key_expr: CompiledExpr,
        /// Memoized body template.
        body: CompiledTemplate,
    },
    /// `<#vlist>` / `<#vgrid>` native virtualized list/grid.
    VList {
        /// True for `<#vgrid>`, false for `<#vlist>`.
        is_grid: bool,
        /// Data source expression (`source={...}`).
        source: CompiledExpr,
        /// Stride expression (`stride={25}`).
        stride: Option<CompiledExpr>,
        /// Overscan expression (`overscan={8}`).
        overscan: Option<CompiledExpr>,
        /// Pin expression (`pin={cur}`).
        pin: Option<CompiledExpr>,
        /// Row variable name.
        item_var: String,
        /// Optional index variable name.
        index_var: Option<String>,
        /// Optional key expression.
        key_expr: Option<CompiledExpr>,
        /// Row template.
        body: CompiledTemplate,
    },
    /// `<#layer popover|modal|sheet|tooltip|menu ...>`.
    Layer {
        /// Layer props (`popover`, `modal`, `anchor`, `side`, `dismiss`, `trap`, `focus`, etc.).
        props: Vec<PropSpec>,
        /// Layer body template.
        body: CompiledTemplate,
    },
    /// `<#split ...>`.
    Split {
        /// Split props (`direction`, `shares`, `on:resize`).
        props: Vec<PropSpec>,
        /// Split pane children template.
        body: CompiledTemplate,
    },
    /// `<#canvas ...>`.
    Canvas {
        /// Canvas props (`width`, `height`, `on:hit`, `on:hover`, `on:wheel`).
        props: Vec<PropSpec>,
        /// Child drawing commands template.
        body: CompiledTemplate,
    },
    /// `<#embed kind="..." .../>`.
    Embed {
        /// Embed kind name.
        kind: String,
        /// Props passed to `UiHost::mount_embed`.
        props: Vec<PropSpec>,
    },
    /// Child `.sui` component, `.tsx` React component, or host-registered native component.
    Component {
        /// Component tag / dotted path (e.g. `"Header"`, `"kit.SearchField"`).
        name: String,
        /// Props passed to the component.
        props: Vec<PropSpec>,
        /// Optional children template passed into `<slot/>` / React `children`.
        children: Option<CompiledTemplate>,
    },
    /// `<slot name="..."/>` composition outlet.
    Slot {
        /// Optional slot name (`None` = default slot).
        name: Option<String>,
        /// Fallback template when parent supplies no slot content.
        fallback: Option<CompiledTemplate>,
    },
}

/// Compiled native template IR (tree of blueprints, fine-grained patch slots, control blocks,
/// and native directives).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompiledTemplate {
    /// Static blueprint nodes indexed by `u32`.
    pub nodes: Vec<BlueprintNode>,
    /// Ordered root references of this template fragment.
    pub roots: Vec<NodeRef>,
    /// Reactive leaf patch slots.
    pub slots: Vec<PatchSlot>,
    /// Control-flow, structural, and component blocks indexed by `u32`.
    pub blocks: Vec<ControlBlock>,
    /// Directives attached to blueprint nodes.
    pub directives: Vec<DirectiveSpec>,
}

impl CompiledTemplate {
    /// Deterministic structural hash of this template's static blueprint nodes & roots,
    /// used by hosts that support [`crate::UiHost::clone_blueprint`] (e.g. `<template>.cloneNode`).
    #[must_use]
    pub fn blueprint_hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.nodes.len().hash(&mut h);
        for bp in &self.nodes {
            match &bp.kind {
                BlueprintKind::Element(t) => {
                    0u8.hash(&mut h);
                    t.hash(&mut h);
                }
                BlueprintKind::Text(t) => {
                    1u8.hash(&mut h);
                    t.hash(&mut h);
                }
                BlueprintKind::Icon(n) => {
                    2u8.hash(&mut h);
                    n.hash(&mut h);
                }
            }
            bp.static_classes.hash(&mut h);
            bp.static_attrs.hash(&mut h);
            bp.part.hash(&mut h);
            bp.children.len().hash(&mut h);
            for child in &bp.children {
                if let NodeRef::Blueprint(cid) = child {
                    cid.hash(&mut h);
                }
            }
        }
        self.roots.len().hash(&mut h);
        for r in &self.roots {
            if let NodeRef::Blueprint(nid) = r {
                nid.hash(&mut h);
            }
        }
        h.finish()
    }
}

/// Compiled scoped stylesheet metadata handed verbatim to [`crate::UiHost::mount_sheet`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyleAsset {
    /// Raw CSS source text.
    pub css: String,
    /// Stable 64-bit hash of `css` for instant style-only hot-reload checks.
    pub content_hash: u64,
    /// Component scope identifier (derived from frontmatter `id` or file path).
    pub scope: String,
}

/// Compiled `.sui` script metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledScript {
    /// Script language (`Python` or `TypeScript`).
    pub lang: ScriptLang,
    /// Dedented source with exact `.sui` line offsets preserved.
    pub source: String,
    /// 1-based `.sui` line number where the script starts.
    pub start_line: u32,
    /// Stable 64-bit hash of `source` for script-diff detection in hot reload.
    pub content_hash: u64,
}

/// Complete compiled `.sui` component definition, ready for mounting or binary baking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledSui {
    /// Source file path or virtual identifier.
    pub path: String,
    /// Component scope identifier (frontmatter `id`, else normalized path).
    pub scope: String,
    /// Frontmatter key-value metadata.
    pub frontmatter: BTreeMap<String, String>,
    /// Optional compiled script section.
    pub script: Option<CompiledScript>,
    /// Compiled template IR.
    pub template: CompiledTemplate,
    /// Stable 64-bit hash of template structure for template-diff detection.
    pub template_hash: u64,
    /// Optional compiled scoped stylesheet.
    pub style: Option<StyleAsset>,
}

/// Error decoding a precompiled [`CompiledSui`] binary blob.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodeError(pub String);

impl core::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DecodeError {}

impl CompiledSui {
    /// Serializes this compiled `.sui` component to a deterministic binary blob suitable for
    /// `build.rs` baking via `include_bytes!`.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut w = Writer(Vec::with_capacity(512));
        w.bytes(&MAGIC);
        w.str(&self.path);
        w.str(&self.scope);
        w.u32(self.frontmatter.len() as u32);
        for (k, v) in &self.frontmatter {
            w.str(k);
            w.str(v);
        }
        w.opt(self.script.as_ref(), |w, s| {
            w.u8(match s.lang {
                ScriptLang::Python => 0,
                ScriptLang::TypeScript => 1,
            });
            w.str(&s.source);
            w.u32(s.start_line);
            w.u64(s.content_hash);
        });
        write_template(&mut w, &self.template);
        w.u64(self.template_hash);
        w.opt(self.style.as_ref(), |w, st| {
            w.str(&st.css);
            w.u64(st.content_hash);
            w.str(&st.scope);
        });
        w.0
    }

    /// Decodes a [`CompiledSui`] previously produced by [`Self::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader { bytes, pos: 0 };
        let magic = r.fixed::<4>()?;
        if magic != MAGIC {
            return Err(DecodeError("invalid SUI binary magic".to_owned()));
        }
        let path = r.str()?;
        let scope = r.str()?;
        let fm_len = r.checked_count()?;
        let mut frontmatter = BTreeMap::new();
        for _ in 0..fm_len {
            let k = r.str()?;
            let v = r.str()?;
            frontmatter.insert(k, v);
        }
        let script = r.opt(|r| {
            let lang = match r.u8()? {
                0 => ScriptLang::Python,
                1 => ScriptLang::TypeScript,
                b => return Err(DecodeError(format!("unknown script lang tag {b}"))),
            };
            let source = r.str()?;
            let start_line = r.u32()?;
            let content_hash = r.u64()?;
            Ok(CompiledScript {
                lang,
                source,
                start_line,
                content_hash,
            })
        })?;
        let template = read_template(&mut r)?;
        let template_hash = r.u64()?;
        let style = r.opt(|r| {
            let css = r.str()?;
            let content_hash = r.u64()?;
            let scope = r.str()?;
            Ok(StyleAsset {
                css,
                content_hash,
                scope,
            })
        })?;
        if r.remaining() != 0 {
            return Err(DecodeError(format!(
                "trailing {} byte(s) in SUI binary",
                r.remaining()
            )));
        }
        Ok(Self {
            path,
            scope,
            frontmatter,
            script,
            template,
            template_hash,
            style,
        })
    }
}

struct Writer(Vec<u8>);

impl Writer {
    fn bytes(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b);
    }
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.bytes(s.as_bytes());
    }
    fn opt<T>(&mut self, v: Option<&T>, f: impl FnOnce(&mut Self, &T)) {
        match v {
            None => self.u8(0),
            Some(inner) => {
                self.u8(1);
                f(self, inner);
            }
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    const fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }
    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        if N > self.remaining() {
            return Err(DecodeError("unexpected EOF in SUI binary".to_owned()));
        }
        let mut arr = [0u8; N];
        arr.copy_from_slice(&self.bytes[self.pos..self.pos + N]);
        self.pos += N;
        Ok(arr)
    }
    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.fixed::<1>()?[0])
    }
    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.fixed::<2>()?))
    }
    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.fixed::<4>()?))
    }
    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.fixed::<8>()?))
    }
    fn checked_count(&mut self) -> Result<usize, DecodeError> {
        let n = self.u32()? as usize;
        if n > self.remaining() {
            return Err(DecodeError(
                "element count exceeds remaining SUI binary bytes".to_owned(),
            ));
        }
        Ok(n)
    }
    fn bool(&mut self) -> Result<bool, DecodeError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            b => Err(DecodeError(format!("invalid bool byte {b} in SUI binary"))),
        }
    }
    fn str(&mut self) -> Result<String, DecodeError> {
        let len = self.u32()? as usize;
        if len > self.remaining() {
            return Err(DecodeError("truncated string in SUI binary".to_owned()));
        }
        let s = std::str::from_utf8(&self.bytes[self.pos..self.pos + len])
            .map_err(|_| DecodeError("invalid UTF-8 in SUI binary".to_owned()))?
            .to_owned();
        self.pos += len;
        Ok(s)
    }
    fn opt<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, DecodeError>,
    ) -> Result<Option<T>, DecodeError> {
        match self.u8()? {
            0 => Ok(None),
            1 => f(self).map(Some),
            tag => Err(DecodeError(format!("invalid option tag {tag}"))),
        }
    }
}

fn write_expr(w: &mut Writer, e: &CompiledExpr) {
    w.str(&e.source);
    w.u32(e.line);
    w.bool(e.has_call);
}

fn read_expr(r: &mut Reader<'_>) -> Result<CompiledExpr, DecodeError> {
    Ok(CompiledExpr {
        source: r.str()?,
        line: r.u32()?,
        has_call: r.bool()?,
    })
}

fn write_prop(w: &mut Writer, p: &PropSpec) {
    match p {
        PropSpec::Static { name, value } => {
            w.u8(0);
            w.str(name);
            w.str(value);
        }
        PropSpec::Dynamic { name, expr } => {
            w.u8(1);
            w.str(name);
            write_expr(w, expr);
        }
        PropSpec::Event { event, handler } => {
            w.u8(2);
            w.str(event);
            write_expr(w, handler);
        }
    }
}

fn read_prop(r: &mut Reader<'_>) -> Result<PropSpec, DecodeError> {
    match r.u8()? {
        0 => Ok(PropSpec::Static {
            name: r.str()?,
            value: r.str()?,
        }),
        1 => Ok(PropSpec::Dynamic {
            name: r.str()?,
            expr: read_expr(r)?,
        }),
        2 => Ok(PropSpec::Event {
            event: r.str()?,
            handler: read_expr(r)?,
        }),
        t => Err(DecodeError(format!("invalid PropSpec tag {t}"))),
    }
}

fn write_template(w: &mut Writer, tpl: &CompiledTemplate) {
    w.u32(tpl.nodes.len() as u32);
    for n in &tpl.nodes {
        match &n.kind {
            BlueprintKind::Element(tag) => {
                w.u8(0);
                w.str(tag);
            }
            BlueprintKind::Text(t) => {
                w.u8(1);
                w.str(t);
            }
            BlueprintKind::Icon(i) => {
                w.u8(2);
                w.str(i);
            }
        }
        w.u32(n.static_classes.len() as u32);
        for c in &n.static_classes {
            w.str(c);
        }
        w.u32(n.static_attrs.len() as u32);
        for (k, v) in &n.static_attrs {
            w.str(k);
            w.str(v);
        }
        w.opt(n.part.as_ref(), |w, p| w.str(p));
        w.opt(n.key_scope.as_ref(), |w, k| w.str(k));
        w.u8(match n.retain {
            RetentionMode::None => 0,
            RetentionMode::Fragment => 1,
            RetentionMode::Windowed => 2,
        });
        w.u32(n.children.len() as u32);
        for &c in &n.children {
            match c {
                NodeRef::Blueprint(id) => {
                    w.u8(0);
                    w.u32(id);
                }
                NodeRef::Block(id) => {
                    w.u8(1);
                    w.u32(id);
                }
            }
        }
    }
    w.u32(tpl.roots.len() as u32);
    for &r in &tpl.roots {
        match r {
            NodeRef::Blueprint(id) => {
                w.u8(0);
                w.u32(id);
            }
            NodeRef::Block(id) => {
                w.u8(1);
                w.u32(id);
            }
        }
    }
    w.u32(tpl.slots.len() as u32);
    for s in &tpl.slots {
        w.u32(s.target_node);
        match &s.kind {
            PatchKind::Text { format_spec } => {
                w.u8(0);
                w.opt(format_spec.as_ref(), |w, fs| w.str(fs));
            }
            PatchKind::Attr(a) => {
                w.u8(1);
                w.str(a);
            }
            PatchKind::ClassToggle(c) => {
                w.u8(2);
                w.str(c);
            }
            PatchKind::StyleProp(p) => {
                w.u8(3);
                w.str(p);
            }
            PatchKind::BindValue { debounce_ms } => {
                w.u8(4);
                w.u32(*debounce_ms);
            }
            PatchKind::IconName => {
                w.u8(5);
            }
        }
        write_expr(w, &s.expr);
    }
    w.u32(tpl.blocks.len() as u32);
    for b in &tpl.blocks {
        write_block(w, b);
    }
    w.u32(tpl.directives.len() as u32);
    for d in &tpl.directives {
        w.u32(d.target_node);
        write_directive(w, &d.kind);
    }
}

fn read_template(r: &mut Reader<'_>) -> Result<CompiledTemplate, DecodeError> {
    let nodes_len = r.checked_count()?;
    let mut nodes = Vec::with_capacity(nodes_len);
    for _ in 0..nodes_len {
        let kind = match r.u8()? {
            0 => BlueprintKind::Element(r.str()?),
            1 => BlueprintKind::Text(r.str()?),
            2 => BlueprintKind::Icon(r.str()?),
            t => return Err(DecodeError(format!("invalid BlueprintKind tag {t}"))),
        };
        let sc_len = r.checked_count()?;
        let mut static_classes = Vec::with_capacity(sc_len);
        for _ in 0..sc_len {
            static_classes.push(r.str()?);
        }
        let sa_len = r.checked_count()?;
        let mut static_attrs = Vec::with_capacity(sa_len);
        for _ in 0..sa_len {
            static_attrs.push((r.str()?, r.str()?));
        }
        let part = r.opt(Reader::str)?;
        let key_scope = r.opt(Reader::str)?;
        let retain = match r.u8()? {
            0 => RetentionMode::None,
            1 => RetentionMode::Fragment,
            2 => RetentionMode::Windowed,
            t => return Err(DecodeError(format!("invalid RetentionMode tag {t}"))),
        };
        let ch_len = r.checked_count()?;
        let mut children = Vec::with_capacity(ch_len);
        for _ in 0..ch_len {
            let tag = r.u8()?;
            let id = r.u32()?;
            children.push(match tag {
                0 => NodeRef::Blueprint(id),
                1 => NodeRef::Block(id),
                t => return Err(DecodeError(format!("invalid NodeRef tag {t}"))),
            });
        }
        nodes.push(BlueprintNode {
            kind,
            static_classes,
            static_attrs,
            part,
            key_scope,
            retain,
            children,
        });
    }
    let roots_len = r.checked_count()?;
    let mut roots = Vec::with_capacity(roots_len);
    for _ in 0..roots_len {
        let tag = r.u8()?;
        let id = r.u32()?;
        roots.push(match tag {
            0 => NodeRef::Blueprint(id),
            1 => NodeRef::Block(id),
            t => return Err(DecodeError(format!("invalid root NodeRef tag {t}"))),
        });
    }
    let slots_len = r.checked_count()?;
    let mut slots = Vec::with_capacity(slots_len);
    for _ in 0..slots_len {
        let target_node = r.u32()?;
        let kind = match r.u8()? {
            0 => PatchKind::Text {
                format_spec: r.opt(Reader::str)?,
            },
            1 => PatchKind::Attr(r.str()?),
            2 => PatchKind::ClassToggle(r.str()?),
            3 => PatchKind::StyleProp(r.str()?),
            4 => PatchKind::BindValue {
                debounce_ms: r.u32()?,
            },
            5 => PatchKind::IconName,
            t => return Err(DecodeError(format!("invalid PatchKind tag {t}"))),
        };
        let expr = read_expr(r)?;
        slots.push(PatchSlot {
            target_node,
            kind,
            expr,
        });
    }
    let blocks_len = r.checked_count()?;
    let mut blocks = Vec::with_capacity(blocks_len);
    for _ in 0..blocks_len {
        blocks.push(read_block(r)?);
    }
    let dirs_len = r.checked_count()?;
    let mut directives = Vec::with_capacity(dirs_len);
    for _ in 0..dirs_len {
        let target_node = r.u32()?;
        let kind = read_directive(r)?;
        directives.push(DirectiveSpec { target_node, kind });
    }
    Ok(CompiledTemplate {
        nodes,
        roots,
        slots,
        blocks,
        directives,
    })
}

fn write_block(w: &mut Writer, b: &ControlBlock) {
    match b {
        ControlBlock::If {
            branches,
            else_template,
        } => {
            w.u8(0);
            w.u32(branches.len() as u32);
            for (c, t) in branches {
                write_expr(w, c);
                write_template(w, t);
            }
            w.opt(else_template.as_ref(), write_template);
        }
        ControlBlock::Match { subject, cases } => {
            w.u8(1);
            write_expr(w, subject);
            w.u32(cases.len() as u32);
            for (p, t) in cases {
                w.opt(p.as_ref(), write_expr);
                write_template(w, t);
            }
        }
        ControlBlock::Each {
            iterable,
            item_var,
            index_var,
            key_expr,
            body,
            empty,
        } => {
            w.u8(2);
            write_expr(w, iterable);
            w.str(item_var);
            w.opt(index_var.as_ref(), |w, s| w.str(s));
            w.opt(key_expr.as_ref(), write_expr);
            write_template(w, body);
            w.opt(empty.as_ref(), write_template);
        }
        ControlBlock::Memo { key_expr, body } => {
            w.u8(3);
            write_expr(w, key_expr);
            write_template(w, body);
        }
        ControlBlock::VList {
            is_grid,
            source,
            stride,
            overscan,
            pin,
            item_var,
            index_var,
            key_expr,
            body,
        } => {
            w.u8(4);
            w.bool(*is_grid);
            write_expr(w, source);
            w.opt(stride.as_ref(), write_expr);
            w.opt(overscan.as_ref(), write_expr);
            w.opt(pin.as_ref(), write_expr);
            w.str(item_var);
            w.opt(index_var.as_ref(), |w, s| w.str(s));
            w.opt(key_expr.as_ref(), write_expr);
            write_template(w, body);
        }
        ControlBlock::Layer { props, body } => {
            w.u8(5);
            w.u32(props.len() as u32);
            for p in props {
                write_prop(w, p);
            }
            write_template(w, body);
        }
        ControlBlock::Split { props, body } => {
            w.u8(6);
            w.u32(props.len() as u32);
            for p in props {
                write_prop(w, p);
            }
            write_template(w, body);
        }
        ControlBlock::Canvas { props, body } => {
            w.u8(7);
            w.u32(props.len() as u32);
            for p in props {
                write_prop(w, p);
            }
            write_template(w, body);
        }
        ControlBlock::Embed { kind, props } => {
            w.u8(8);
            w.str(kind);
            w.u32(props.len() as u32);
            for p in props {
                write_prop(w, p);
            }
        }
        ControlBlock::Component {
            name,
            props,
            children,
        } => {
            w.u8(9);
            w.str(name);
            w.u32(props.len() as u32);
            for p in props {
                write_prop(w, p);
            }
            w.opt(children.as_ref(), write_template);
        }
        ControlBlock::Slot { name, fallback } => {
            w.u8(10);
            w.opt(name.as_ref(), |w, s| w.str(s));
            w.opt(fallback.as_ref(), write_template);
        }
    }
}

fn read_block(r: &mut Reader<'_>) -> Result<ControlBlock, DecodeError> {
    match r.u8()? {
        0 => {
            let n = r.checked_count()?;
            let mut branches = Vec::with_capacity(n);
            for _ in 0..n {
                branches.push((read_expr(r)?, read_template(r)?));
            }
            let else_template = r.opt(read_template)?;
            Ok(ControlBlock::If {
                branches,
                else_template,
            })
        }
        1 => {
            let subject = read_expr(r)?;
            let n = r.checked_count()?;
            let mut cases = Vec::with_capacity(n);
            for _ in 0..n {
                cases.push((r.opt(read_expr)?, read_template(r)?));
            }
            Ok(ControlBlock::Match { subject, cases })
        }
        2 => Ok(ControlBlock::Each {
            iterable: read_expr(r)?,
            item_var: r.str()?,
            index_var: r.opt(Reader::str)?,
            key_expr: r.opt(read_expr)?,
            body: read_template(r)?,
            empty: r.opt(read_template)?,
        }),
        3 => Ok(ControlBlock::Memo {
            key_expr: read_expr(r)?,
            body: read_template(r)?,
        }),
        4 => Ok(ControlBlock::VList {
            is_grid: r.bool()?,
            source: read_expr(r)?,
            stride: r.opt(read_expr)?,
            overscan: r.opt(read_expr)?,
            pin: r.opt(read_expr)?,
            item_var: r.str()?,
            index_var: r.opt(Reader::str)?,
            key_expr: r.opt(read_expr)?,
            body: read_template(r)?,
        }),
        5 => {
            let n = r.checked_count()?;
            let mut props = Vec::with_capacity(n);
            for _ in 0..n {
                props.push(read_prop(r)?);
            }
            Ok(ControlBlock::Layer {
                props,
                body: read_template(r)?,
            })
        }
        6 => {
            let n = r.checked_count()?;
            let mut props = Vec::with_capacity(n);
            for _ in 0..n {
                props.push(read_prop(r)?);
            }
            Ok(ControlBlock::Split {
                props,
                body: read_template(r)?,
            })
        }
        7 => {
            let n = r.checked_count()?;
            let mut props = Vec::with_capacity(n);
            for _ in 0..n {
                props.push(read_prop(r)?);
            }
            Ok(ControlBlock::Canvas {
                props,
                body: read_template(r)?,
            })
        }
        8 => {
            let kind = r.str()?;
            let n = r.checked_count()?;
            let mut props = Vec::with_capacity(n);
            for _ in 0..n {
                props.push(read_prop(r)?);
            }
            Ok(ControlBlock::Embed { kind, props })
        }
        9 => {
            let name = r.str()?;
            let n = r.checked_count()?;
            let mut props = Vec::with_capacity(n);
            for _ in 0..n {
                props.push(read_prop(r)?);
            }
            let children = r.opt(read_template)?;
            Ok(ControlBlock::Component {
                name,
                props,
                children,
            })
        }
        10 => Ok(ControlBlock::Slot {
            name: r.opt(Reader::str)?,
            fallback: r.opt(read_template)?,
        }),
        t => Err(DecodeError(format!("invalid ControlBlock tag {t}"))),
    }
}

fn write_directive(w: &mut Writer, d: &DirectiveKind) {
    match d {
        DirectiveKind::Event {
            event,
            modifiers,
            handler,
        } => {
            w.u8(0);
            w.str(event);
            w.u16(modifiers.0);
            write_expr(w, handler);
        }
        DirectiveKind::BindValueWrite {
            target,
            debounce_ms,
        } => {
            w.u8(1);
            w.str(target);
            w.u32(*debounce_ms);
        }
        DirectiveKind::Ref { target } => {
            w.u8(2);
            w.str(target);
        }
        DirectiveKind::Flip(e) => {
            w.u8(3);
            write_expr(w, e);
        }
        DirectiveKind::Glide(e) => {
            w.u8(4);
            write_expr(w, e);
        }
        DirectiveKind::Exit {
            is_class,
            value,
            is_expr,
        } => {
            w.u8(5);
            w.bool(*is_class);
            w.str(value);
            w.bool(*is_expr);
        }
        DirectiveKind::Drag(e) => {
            w.u8(6);
            w.opt(e.as_ref(), write_expr);
        }
        DirectiveKind::Drop(e) => {
            w.u8(7);
            w.opt(e.as_ref(), write_expr);
        }
        DirectiveKind::Swipe(e) => {
            w.u8(8);
            w.opt(e.as_ref(), write_expr);
        }
        DirectiveKind::Follow(e) => {
            w.u8(9);
            w.opt(e.as_ref(), write_expr);
        }
        DirectiveKind::PreserveFocus => w.u8(10),
    }
}

fn read_directive(r: &mut Reader<'_>) -> Result<DirectiveKind, DecodeError> {
    match r.u8()? {
        0 => Ok(DirectiveKind::Event {
            event: r.str()?,
            modifiers: EventModifiers(r.u16()?),
            handler: read_expr(r)?,
        }),
        1 => Ok(DirectiveKind::BindValueWrite {
            target: r.str()?,
            debounce_ms: r.u32()?,
        }),
        2 => Ok(DirectiveKind::Ref { target: r.str()? }),
        3 => Ok(DirectiveKind::Flip(read_expr(r)?)),
        4 => Ok(DirectiveKind::Glide(read_expr(r)?)),
        5 => Ok(DirectiveKind::Exit {
            is_class: r.bool()?,
            value: r.str()?,
            is_expr: r.bool()?,
        }),
        6 => Ok(DirectiveKind::Drag(r.opt(read_expr)?)),
        7 => Ok(DirectiveKind::Drop(r.opt(read_expr)?)),
        8 => Ok(DirectiveKind::Swipe(r.opt(read_expr)?)),
        9 => Ok(DirectiveKind::Follow(r.opt(read_expr)?)),
        10 => Ok(DirectiveKind::PreserveFocus),
        t => Err(DecodeError(format!("invalid DirectiveKind tag {t}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expr(source: &str, line: u32, has_call: bool) -> CompiledExpr {
        CompiledExpr {
            source: source.to_owned(),
            line,
            has_call,
        }
    }

    fn text_tpl(text: &str) -> CompiledTemplate {
        CompiledTemplate {
            nodes: vec![BlueprintNode {
                kind: BlueprintKind::Text(text.to_owned()),
                static_classes: Vec::new(),
                static_attrs: Vec::new(),
                part: None,
                key_scope: None,
                retain: RetentionMode::None,
                children: Vec::new(),
            }],
            roots: vec![NodeRef::Blueprint(0)],
            slots: Vec::new(),
            blocks: Vec::new(),
            directives: Vec::new(),
        }
    }

    fn full_compiled_sui() -> CompiledSui {
        let mut frontmatter = BTreeMap::new();
        frontmatter.insert("id".to_owned(), "demo.kitchen-sink".to_owned());
        frontmatter.insert("name".to_owned(), "kitchen-sink".to_owned());
        frontmatter.insert("version".to_owned(), "1.0.0".to_owned());

        let all_props = vec![
            PropSpec::Static {
                name: "mode".to_owned(),
                value: "compact".to_owned(),
            },
            PropSpec::Dynamic {
                name: "count".to_owned(),
                expr: expr("len(items)", 12, true),
            },
            PropSpec::Event {
                event: "change".to_owned(),
                handler: expr("on_change", 13, false),
            },
        ];

        let all_mods = EventModifiers::STOP
            .with(EventModifiers::PREVENT)
            .with(EventModifiers::SELF)
            .with(EventModifiers::KEEP_FOCUS)
            .with(EventModifiers::NOT_IN_FIELD)
            .with(EventModifiers::COALESCE);

        let template = CompiledTemplate {
            nodes: vec![
                BlueprintNode {
                    kind: BlueprintKind::Element("div".to_owned()),
                    static_classes: vec!["card".to_owned(), "elevated".to_owned()],
                    static_attrs: vec![("role".to_owned(), "region".to_owned())],
                    part: Some("shell".to_owned()),
                    key_scope: Some("cards".to_owned()),
                    retain: RetentionMode::Fragment,
                    children: vec![
                        NodeRef::Blueprint(1),
                        NodeRef::Blueprint(2),
                        NodeRef::Block(0),
                    ],
                },
                BlueprintNode {
                    kind: BlueprintKind::Text("hello".to_owned()),
                    static_classes: Vec::new(),
                    static_attrs: Vec::new(),
                    part: None,
                    key_scope: None,
                    retain: RetentionMode::Windowed,
                    children: Vec::new(),
                },
                BlueprintNode {
                    kind: BlueprintKind::Icon("search".to_owned()),
                    static_classes: Vec::new(),
                    static_attrs: Vec::new(),
                    part: None,
                    key_scope: None,
                    retain: RetentionMode::None,
                    children: Vec::new(),
                },
            ],
            roots: vec![NodeRef::Blueprint(0), NodeRef::Block(1)],
            slots: vec![
                PatchSlot {
                    target_node: 1,
                    kind: PatchKind::Text {
                        format_spec: Some(".2f".to_owned()),
                    },
                    expr: expr("price", 20, false),
                },
                PatchSlot {
                    target_node: 0,
                    kind: PatchKind::Attr("aria-label".to_owned()),
                    expr: expr("label()", 21, true),
                },
                PatchSlot {
                    target_node: 0,
                    kind: PatchKind::ClassToggle("active".to_owned()),
                    expr: expr("is_active", 22, false),
                },
                PatchSlot {
                    target_node: 0,
                    kind: PatchKind::StyleProp("--cols".to_owned()),
                    expr: expr("cols", 23, false),
                },
                PatchSlot {
                    target_node: 0,
                    kind: PatchKind::BindValue { debounce_ms: 150 },
                    expr: expr("query", 24, false),
                },
                PatchSlot {
                    target_node: 2,
                    kind: PatchKind::IconName,
                    expr: expr("icon_name", 25, false),
                },
            ],
            blocks: vec![
                ControlBlock::If {
                    branches: vec![
                        (expr("a", 30, false), text_tpl("A")),
                        (expr("b", 31, false), text_tpl("B")),
                    ],
                    else_template: Some(text_tpl("C")),
                },
                ControlBlock::Match {
                    subject: expr("status", 32, false),
                    cases: vec![
                        (Some(expr("\"ok\"", 33, false)), text_tpl("OK")),
                        (None, text_tpl("Other")),
                    ],
                },
                ControlBlock::Each {
                    iterable: expr("items", 34, false),
                    item_var: "(k, v)".to_owned(),
                    index_var: Some("idx".to_owned()),
                    key_expr: Some(expr("k", 34, false)),
                    body: text_tpl("row"),
                    empty: Some(text_tpl("empty")),
                },
                ControlBlock::Memo {
                    key_expr: expr("(a, b)", 35, false),
                    body: text_tpl("memo"),
                },
                ControlBlock::VList {
                    is_grid: true,
                    source: expr("rows", 36, false),
                    stride: Some(expr("32", 36, false)),
                    overscan: Some(expr("6", 36, false)),
                    pin: Some(expr("cur", 36, false)),
                    item_var: "row".to_owned(),
                    index_var: Some("i".to_owned()),
                    key_expr: Some(expr("row.id", 36, false)),
                    body: text_tpl("cell"),
                },
                ControlBlock::Layer {
                    props: all_props.clone(),
                    body: text_tpl("layer"),
                },
                ControlBlock::Split {
                    props: all_props.clone(),
                    body: text_tpl("split"),
                },
                ControlBlock::Canvas {
                    props: all_props.clone(),
                    body: text_tpl("canvas"),
                },
                ControlBlock::Embed {
                    kind: "terminal".to_owned(),
                    props: all_props.clone(),
                },
                ControlBlock::Component {
                    name: "kit.SearchField".to_owned(),
                    props: all_props,
                    children: Some(text_tpl("child")),
                },
                ControlBlock::Slot {
                    name: Some("header".to_owned()),
                    fallback: Some(text_tpl("default header")),
                },
            ],
            directives: vec![
                DirectiveSpec {
                    target_node: 0,
                    kind: DirectiveKind::Event {
                        event: "keydown".to_owned(),
                        modifiers: all_mods,
                        handler: expr("on_key", 40, false),
                    },
                },
                DirectiveSpec {
                    target_node: 0,
                    kind: DirectiveKind::BindValueWrite {
                        target: "query".to_owned(),
                        debounce_ms: 150,
                    },
                },
                DirectiveSpec {
                    target_node: 0,
                    kind: DirectiveKind::Ref {
                        target: "el_ref".to_owned(),
                    },
                },
                DirectiveSpec {
                    target_node: 0,
                    kind: DirectiveKind::Flip(expr("{\"ms\": 200}", 41, false)),
                },
                DirectiveSpec {
                    target_node: 0,
                    kind: DirectiveKind::Glide(expr("card.id", 42, false)),
                },
                DirectiveSpec {
                    target_node: 0,
                    kind: DirectiveKind::Exit {
                        is_class: true,
                        value: "closing".to_owned(),
                        is_expr: false,
                    },
                },
                DirectiveSpec {
                    target_node: 0,
                    kind: DirectiveKind::Drag(Some(expr("card", 43, false))),
                },
                DirectiveSpec {
                    target_node: 0,
                    kind: DirectiveKind::Drop(Some(expr("on_drop", 44, false))),
                },
                DirectiveSpec {
                    target_node: 0,
                    kind: DirectiveKind::Swipe(None),
                },
                DirectiveSpec {
                    target_node: 0,
                    kind: DirectiveKind::Follow(Some(expr("auto_scroll", 45, false))),
                },
                DirectiveSpec {
                    target_node: 0,
                    kind: DirectiveKind::PreserveFocus,
                },
            ],
        };

        CompiledSui {
            path: "ui/kitchen_sink.sui".to_owned(),
            scope: "demo.kitchen-sink".to_owned(),
            frontmatter,
            script: Some(CompiledScript {
                lang: ScriptLang::TypeScript,
                source: "export let count = 0;\n".to_owned(),
                start_line: 6,
                content_hash: 0xDEAD_BEEF_CAFE_BABE,
            }),
            template,
            template_hash: 0x1234_5678_9ABC_DEF0,
            style: Some(StyleAsset {
                css: ":host { display: flex; }".to_owned(),
                content_hash: 0xFEED_FACE_0102_0304,
                scope: "demo.kitchen-sink".to_owned(),
            }),
        }
    }

    #[test]
    fn binary_roundtrip_preserves_every_ir_variant_deterministically() {
        let original = full_compiled_sui();
        let bytes1 = original.to_bytes();
        let bytes2 = original.to_bytes();
        assert_eq!(bytes1, bytes2, "serialization must be deterministic");

        let decoded = CompiledSui::from_bytes(&bytes1).expect("from_bytes");
        assert_eq!(original, decoded);
        assert_eq!(decoded.to_bytes(), bytes1);
    }

    #[test]
    fn binary_decoder_rejects_corrupt_truncated_and_trailing_inputs() {
        let valid = full_compiled_sui().to_bytes();

        // Bad magic
        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert!(CompiledSui::from_bytes(&bad_magic).is_err());

        // Trailing garbage
        let mut trailing = valid.clone();
        trailing.push(0x42);
        let err = CompiledSui::from_bytes(&trailing).expect_err("trailing bytes");
        assert!(err.0.contains("trailing"));

        // Every truncated prefix must error cleanly (never panic)
        for cut in 0..valid.len() {
            assert!(
                CompiledSui::from_bytes(&valid[..cut]).is_err(),
                "prefix of length {cut} should fail decoding"
            );
        }

        // Absurdly huge count (0xFFFF_FFFF) must error cleanly without OOM/panic
        let mut huge_fm = b"SUI1".to_vec();
        huge_fm.extend_from_slice(&0u32.to_le_bytes()); // path ""
        huge_fm.extend_from_slice(&0u32.to_le_bytes()); // scope ""
        huge_fm.extend_from_slice(&u32::MAX.to_le_bytes()); // frontmatter len = u32::MAX
        assert!(CompiledSui::from_bytes(&huge_fm).is_err());

        // Invalid UTF-8 in string
        let mut bad_utf8 = b"SUI1".to_vec();
        bad_utf8.extend_from_slice(&2u32.to_le_bytes());
        bad_utf8.extend_from_slice(&[0xFF, 0xFE]);
        let err = CompiledSui::from_bytes(&bad_utf8).expect_err("bad utf8");
        assert!(err.0.contains("UTF-8"));
    }
}
