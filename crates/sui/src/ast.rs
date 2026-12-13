//! Abstract syntax tree for parsed `.sui` single-file components.

use std::collections::BTreeMap;

use crate::host::EventModifiers;

/// Source span (1-based line and column) inside a `.sui` file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    /// Byte offset of start.
    pub start: usize,
    /// Byte offset of end.
    pub end: usize,
    /// 1-based line number of start.
    pub line: u32,
    /// 1-based column number of start.
    pub col: u32,
}

/// Script language inside `<script>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScriptLang {
    /// Default: Python 3.15.
    #[default]
    Python,
    /// `TypeScript` / `JavaScript` (`<script lang="ts">` or `<script lang="js">`).
    TypeScript,
}

/// Parsed `<script>` section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptBlock {
    /// Language of the script block.
    pub lang: ScriptLang,
    /// Raw text inside `<script>...</script>`.
    pub raw_source: String,
    /// 1-based line number of the first byte inside `<script>`.
    pub start_line: u32,
}

/// Parsed `<style>` section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyleBlock {
    /// Raw CSS text inside `<style>...</style>`.
    pub source: String,
    /// 1-based line number of the first byte inside `<style>`.
    pub start_line: u32,
    /// Whether the `scoped` attribute was explicitly specified on `<style>`.
    pub scoped: bool,
    /// Optional `lang="..."` attribute value (e.g. `"css"`).
    pub lang: Option<String>,
}

/// Complete parsed `.sui` single-file component.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuiAst {
    /// Optional YAML-subset frontmatter key-value metadata (`--- ... ---`).
    pub frontmatter: BTreeMap<String, String>,
    /// Optional `<script>` block.
    pub script: Option<ScriptBlock>,
    /// Template root nodes.
    pub template: Vec<TemplateNode>,
    /// Optional `<style>` block.
    pub style: Option<StyleBlock>,
}

/// An attribute, binding, event listener, or directive attached to an element or component.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Attr {
    /// Static attribute `name="value"` (or bare boolean attribute `disabled`).
    Static {
        /// Attribute name.
        name: String,
        /// Attribute string value.
        value: String,
    },
    /// Dynamic attribute `name={expr}`.
    Dynamic {
        /// Attribute name.
        name: String,
        /// Expression source.
        expr: String,
        /// Source span.
        span: Span,
    },
    /// Conditional class toggle `class:foo={expr}` (or shorthand `class:foo`).
    ClassToggle {
        /// Class name.
        class: String,
        /// Condition expression source.
        expr: String,
        /// Source span.
        span: Span,
    },
    /// Dynamic inline style or CSS custom property `style:prop={expr}` / `style:--var={expr}`.
    StyleProp {
        /// Property name.
        prop: String,
        /// Value expression source.
        expr: String,
        /// Source span.
        span: Span,
    },
    /// Controlled input binding `bind:value[|debounce:N]={var}`.
    BindValue {
        /// Variable / target expression source.
        expr: String,
        /// Debounce duration in milliseconds (`0` for immediate).
        debounce_ms: u32,
        /// Source span.
        span: Span,
    },
    /// Controlled checkbox binding `bind:checked={var}`.
    BindChecked {
        /// Variable / target expression source.
        expr: String,
        /// Source span.
        span: Span,
    },
    /// Node reference `ref={expr}` or `bind:this={expr}`.
    Ref {
        /// Target variable / ref expression.
        expr: String,
        /// Source span.
        span: Span,
    },
    /// Event handler `on:event[|mod...]={expr}`.
    Event {
        /// Event name.
        event: String,
        /// Synchronous host modifier flags.
        modifiers: EventModifiers,
        /// Handler expression source.
        expr: String,
        /// Source span.
        span: Span,
    },
    /// Animation directive `animate:flip={opts}` or `animate:glide={key}`.
    Animate {
        /// Animation kind (`"flip"`, `"glide"`).
        kind: String,
        /// Options/key expression source.
        expr: String,
        /// Source span.
        span: Span,
    },
    /// Exit transition directive `out:exit="fade"` or `out:exit:class="closing"`.
    Exit {
        /// Whether `:class` modifier was specified.
        is_class: bool,
        /// Static string or expression value.
        value: String,
        /// Whether `value` is a dynamic expression.
        is_expr: bool,
        /// Source span.
        span: Span,
    },
    /// Action / gesture directive `use:<kind>[={opts}]` (`drag`, `drop`, `swipe`, `follow`,
    /// `preserve-focus`).
    Use {
        /// Directive name.
        kind: String,
        /// Optional expression source.
        expr: Option<String>,
        /// Source span.
        span: Span,
    },
}

/// A single node inside a `.sui` template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TemplateNode {
    /// Static literal text.
    Text(String),
    /// Dynamic text interpolation `{expr}` or `{expr:format_spec}`.
    Interpolation {
        /// Expression source.
        expr: String,
        /// Optional Python format specifier (e.g. `".1f"`).
        format_spec: Option<String>,
        /// Source span.
        span: Span,
    },
    /// Element (`<div>`), component (`<Child>` / `<kit.Button>`), icon (`<i:name/>`),
    /// slot (`<slot name="..."/>`), or native primitive (`<#vlist>`, `<#vgrid>`, `<#layer>`,
    /// `<#split>`, `<#canvas>`, `<#embed>`).
    Element(ElementNode),
    /// `{#if cond}...{:elif cond2}...{:else}...{/if}` block.
    If {
        /// `(condition_expr, branch_children)` pairs.
        branches: Vec<(String, Vec<Self>, Span)>,
        /// Optional `{:else}` children.
        else_branch: Vec<Self>,
    },
    /// `{#match expr}{:case pat}...{/match}` block.
    Match {
        /// Subject expression.
        subject: String,
        /// `(pattern_expr, branch_children)` pairs (`"_"` is wildcard default).
        cases: Vec<(String, Vec<Self>, Span)>,
        /// Source span.
        span: Span,
    },
    /// `{#each iter as item[, idx] [(key)]}...{:empty}...{/each}` block.
    Each {
        /// Iterable expression.
        iterable: String,
        /// Item binding variable name.
        item_var: String,
        /// Optional index variable name.
        index_var: Option<String>,
        /// Optional key expression `(key_expr)`.
        key_expr: Option<String>,
        /// Loop body children.
        body: Vec<Self>,
        /// Optional `{:empty}` fallback children.
        empty: Vec<Self>,
        /// Source span.
        span: Span,
    },
    /// `{#memo (k1, k2, ...)}...{/memo}` explicit memo key barrier.
    Memo {
        /// Key tuple expression.
        key_expr: String,
        /// Memoized body children.
        body: Vec<Self>,
        /// Source span.
        span: Span,
    },
}

/// Kind of element tag parsed from a `.sui` template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ElementKind {
    /// Standard lowercase HTML/SVG element (`div`, `span`, `input`, `svg`, ...).
    Html(String),
    /// Icon leaf with static name (`<i:search/>`) or dynamic expression (`<i:{icon_expr}/>`).
    Icon {
        /// Static icon name or expression source.
        name_or_expr: String,
        /// True when `{expr}` dynamic syntax was used.
        dynamic: bool,
    },
    /// User `.sui` / `.tsx` component or host-registered native component (`<Header>`, `<kit.Button>`).
    Component(String),
    /// Named or default composition slot (`<slot/>` or `<slot name="header"/>`).
    Slot(Option<String>),
    /// Native virtualized list `<#vlist source={src} stride={25} overscan={8} pin={cur} as row, i (row.key)>`.
    VList {
        /// Row variable name (`as row`).
        item_var: String,
        /// Optional index variable name (`, i`).
        index_var: Option<String>,
        /// Optional key expression (`(row.key)`).
        key_expr: Option<String>,
    },
    /// Native virtualized grid `<#vgrid ...>`.
    VGrid {
        /// Item variable name.
        item_var: String,
        /// Optional index variable name.
        index_var: Option<String>,
        /// Optional key expression.
        key_expr: Option<String>,
    },
    /// Native top-layer overlay `<#layer popover|modal|sheet|tooltip|menu ...>`.
    Layer,
    /// Native resizable split view `<#split ...>`.
    Split,
    /// Native retained 2D canvas `<#canvas ...>`.
    Canvas,
    /// Native opaque host leaf `<#embed kind="..." .../>`.
    Embed,
}

/// Parsed element/component/primitive node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElementNode {
    /// Element classification.
    pub kind: ElementKind,
    /// Attached attributes, bindings, events, and directives.
    pub attrs: Vec<Attr>,
    /// Child template nodes.
    pub children: Vec<TemplateNode>,
    /// Source span of the opening tag.
    pub span: Span,
}
