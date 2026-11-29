//! Bun.build's CSS frontend. The linker resolves URLs (including virtual files);
//! only the CSS parser sees or edits CSS tokens.

use super::{Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet, Str, Thread, Value, VmThread, borrowed_rust_text, new_str, syntax_error, type_error};
use lightningcss::css_modules::{Config, CssModuleReference, Pattern};
use lightningcss::rules::CssRule;
use lightningcss::stylesheet::{ParserOptions, PrinterOptions, StyleSheet};
use lightningcss::traits::ToCss;
use lightningcss::values::url::Url;
use lightningcss::visitor::{Visit, VisitTypes, Visitor};
use serde_json::{Value as Json, json};

static SIG: NativeSig = NativeSig {
    entry: typed as *const (), thread: true, args: &[SigArg::Value; 4], ret: SigRet::Value,
    effects: SigEffects::READS.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
};
pub(super) const PREPARE: MethodDef = MethodDef::method("prepareCSS", NativeFn::Positional { min: 4, max: 4, f: prepare }).with_sig(&SIG);

struct Urls<'a> {
    dependencies: Vec<(String, u32, u32)>,
    replacements: Option<std::vec::IntoIter<Option<String>>>,
    source: &'a str,
}
impl<'i> Visitor<'i> for Urls<'_> {
    type Error = String;
    fn visit_types(&self) -> VisitTypes { VisitTypes::URLS }
    fn visit_url(&mut self, url: &mut Url<'i>) -> Result<(), String> {
        if let Some(iter) = &mut self.replacements {
            if let Some(value) = iter.next().ok_or_else(|| format!("URL count changed in {}", self.source))? {
                url.url = value.into();
            }
        } else {
            self.dependencies.push((url.url.to_string(), url.loc.line, url.loc.column));
        }
        Ok(())
    }
}

fn compile(source: &str, filename: &str, compact: bool, replacements: Option<&str>) -> Result<String, String> {
    let modules = filename.ends_with(".module.css");
    let options = ParserOptions {
        filename: filename.to_owned(),
        css_modules: modules.then(|| {
            let hash = super::super::wyhash::legacy_hash(filename.as_bytes()) as u32;
            let suffix = base64_simd::URL_SAFE_NO_PAD.encode_to_string(hash.to_le_bytes());
            Config { pattern: Pattern::parse(&format!("[local]_{suffix}")).expect("base64url contains no brackets"), ..Config::default() }
        }),
        ..ParserOptions::default()
    };
    let printer = || PrinterOptions { minify: compact, ..PrinterOptions::default() };
    let mut sheet = StyleSheet::parse(source, options).map_err(|e| e.to_string())?;
    let mut imports = Vec::new();
    if replacements.is_none() {
        for rule in &sheet.rules.0 {
            if let CssRule::Import(r) = rule {
                let css = |res: Result<String, _>| res.map_err(|e: lightningcss::error::PrinterError| e.to_string());
                let layer = match &r.layer {
                    None => None,
                    Some(None) => Some(String::new()),
                    Some(Some(name)) => Some(css(name.to_css_string(printer()))?),
                };
                let supports = r.supports.as_ref().map(|s| css(s.to_css_string(printer()))).transpose()?;
                let media = if r.media.media_queries.is_empty() { None } else { Some(css(r.media.to_css_string(printer()))?) };
                imports.push((r.url.to_string(), r.loc.line + 1, r.loc.column, layer, supports, media));
            }
        }
    }
    sheet.rules.0.retain(|rule| !matches!(rule, CssRule::Import(_)));
    let replacements = replacements.map(serde_json::from_str::<Vec<Option<String>>>).transpose().map_err(|e| e.to_string())?.map(Vec::into_iter);
    let mut urls = Urls { dependencies: Vec::new(), replacements, source: filename };
    sheet.visit(&mut urls)?;
    // The optimizer drops empty selectors. Their class names still belong to the module's JS API.
    let mut classes = serde_json::Map::new();
    if modules && urls.replacements.is_none() {
        let unoptimized = sheet.to_css(printer()).map_err(|e| e.to_string())?;
        for (key, export) in unoptimized.exports.into_iter().flatten() {
            let composes: Vec<_> = export.composes.into_iter().map(|r| match r {
                CssModuleReference::Local { name } => json!(["local", name]),
                CssModuleReference::Global { name } => json!(["global", name]),
                CssModuleReference::Dependency { name, specifier } => json!(["import", name, specifier]),
            }).collect();
            classes.insert(key, json!([export.name, composes]));
        }
    }
    sheet.minify(Default::default()).map_err(|e| e.to_string())?;
    let printed = sheet.to_css(printer()).map_err(|e| e.to_string())?;
    if urls.replacements.is_some() { return Ok(printed.code); }
    serde_json::to_string(&(printed.code, imports, urls.dependencies, Json::Object(classes))).map_err(|e| e.to_string())
}

fn prepare(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (Some(source), Some(filename)) = (Gc::<Str>::exact(args[0]), Gc::<Str>::exact(args[1])) else {
        return Err(type_error(rt, "expected CSS source and filename"));
    };
    let replacements = Gc::<Str>::exact(args[3]);
    let replacements = replacements.as_ref().map(borrowed_rust_text);
    let result = compile(&borrowed_rust_text(&source), &borrowed_rust_text(&filename), args[2] == Value::TRUE, replacements.as_deref()).map_err(|e| syntax_error(rt, e))?;
    new_str(rt, &result)
}
extern "C" fn typed(th: *mut Thread, source: Value, filename: Value, compact: Value, replacements: Value) -> Value {
    // SAFETY: fast-call entries exclusively borrow the current mutator's thread for the call.
    let vm = unsafe { VmThread::from_thread(th) };
    prepare(&mut vm.rt, Value::UNDEFINED, &[source, filename, compact, replacements]).unwrap_or(Value::ERR)
}
