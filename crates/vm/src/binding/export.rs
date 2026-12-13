//! Single-list export tables and module descriptors for `#[native]` items (E1, E5).
//!
//! Each `#[native]` function emits `name::EXPORT` and each `#[native] impl` emits
//! `Type::EXPORT`, holding both languages' definitions plus their compile-time schema.
//! Submodules keep one `static EXPORTS: &[Export] = exports![...]` instead of mirrored
//! `PY`/`JS` lists, and [`Module`] + [`native_module!`] replace repeated Python and
//! JavaScript module-installation glue.

use abi::{Value, rooted};
use objects::dict::{self, Dict};
use objects::{Exc, Gc, MethodDef, PyResult, descr, intern, string};

use super::class::Class;
use super::open::{OpenClass, PyOpenClass};
use super::schema::{ClassSchema, FnSchema, ModuleSchema};
use crate::state::VmThread;

/// One item in a module's static export list, carrying both languages' definitions and its
/// compile-time declaration schema.
///
/// Export lists must be `static` (not `const`) so every installed [`MethodDef`] keeps one
/// stable address for identity checks and typed-call guards.
#[derive(Clone, Copy, Debug)]
pub enum Export {
    /// A free function exported to Python, JavaScript, or both.
    Function {
        /// Python method definition, if exported to Python.
        py: Option<MethodDef>,
        /// JavaScript method definition, if exported to JavaScript.
        js: Option<MethodDef>,
        /// Compile-time declaration schema, if available.
        schema: Option<&'static FnSchema>,
    },
    /// A payload-backed native class exported to Python, JavaScript, or both.
    Class {
        /// Python class handle, if exported to Python.
        py: Option<&'static Class>,
        /// JavaScript class handle, if exported to JavaScript.
        js: Option<&'static Class>,
        /// Compile-time declaration schema, if available.
        schema: Option<&'static ClassSchema>,
    },
    /// A JavaScript open class (`#[native(js, open)]`).
    Open(&'static OpenClass),
    /// A Python open class (`#[native(py, open)]`).
    PyOpen(&'static PyOpenClass),
    /// A nested export slice from a submodule.
    Group(&'static [Self]),
}

impl Export {
    /// Finds the Python [`MethodDef`] named `name` inside `exports`, if any.
    #[must_use]
    pub fn find_py(exports: &'static [Self], name: &str) -> Option<&'static MethodDef> {
        for item in exports {
            match item {
                Self::Function { py: Some(def), .. } if def.name == name => return Some(def),
                Self::Group(sub) => {
                    if let Some(found) = Self::find_py(sub, name) {
                        return Some(found);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// Finds the JavaScript [`MethodDef`] named `name` inside `exports`, if any.
    #[must_use]
    pub fn find_js(exports: &'static [Self], name: &str) -> Option<&'static MethodDef> {
        for item in exports {
            match item {
                Self::Function { js: Some(def), .. } if def.name == name => return Some(def),
                Self::Group(sub) => {
                    if let Some(found) = Self::find_js(sub, name) {
                        return Some(found);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

/// Installs every Python entry of `exports` into the Python module `module`, in list order.
///
/// # Errors
/// Raises `TypeError` if `module` is not a module object, and propagates allocation or class
/// installation failures.
pub fn install_python(vm: &mut VmThread, module: Value, exports: &'static [Export]) -> PyResult<()> {
    let Some(module_obj) = Gc::<crate::module::Module>::downcast(module) else {
        return Err(vm.rt.raise(Exc::TypeError, "expected a module object"));
    };
    let namespace = crate::module::namespace(module_obj);
    for item in exports {
        match item {
            Export::Function { py: Some(def), .. } => {
                let key = intern::intern_static(&mut vm.rt, def.name)?;
                let function = descr::new_native_function(&mut vm.rt, def, module)?;
                dict::setitem(&mut vm.rt, namespace, key, function)?;
            }
            Export::Class { py: Some(class), .. } => {
                let key = intern::intern_static(&mut vm.rt, class.name())?;
                let ty = class.install(vm)?;
                dict::setitem(&mut vm.rt, namespace, key, ty)?;
            }
            Export::PyOpen(class) => {
                let short = class.qualname.rsplit('.').next().unwrap_or(class.qualname);
                let key = intern::intern_static(&mut vm.rt, short)?;
                let ty = class.install(vm)?;
                dict::setitem(&mut vm.rt, namespace, key, ty)?;
            }
            Export::Group(sub) => install_python(vm, module, sub)?,
            _ => {}
        }
    }
    Ok(())
}

/// Installs every JavaScript entry of `exports` into the namespace dict `namespace`, in list
/// order.
///
/// # Errors
/// Propagates allocation or class installation failures.
pub fn install_javascript(
    vm: &mut VmThread,
    namespace: Gc<Dict>,
    exports: &'static [Export],
) -> PyResult<()> {
    for item in exports {
        match item {
            Export::Function { js: Some(def), .. } => {
                crate::js_runtime::add_natives(&mut vm.rt, namespace, core::slice::from_ref(def))?;
            }
            Export::Class { js: Some(class), .. } => {
                let key = intern::intern_static(&mut vm.rt, class.name())?;
                let ty = class.install(vm)?;
                dict::setitem(&mut vm.rt, namespace, key, ty)?;
            }
            Export::Open(class) => {
                let key = intern::intern_static(&mut vm.rt, class.name)?;
                let ty = class.install(vm)?;
                dict::setitem(&mut vm.rt, namespace, key, ty)?;
            }
            Export::Group(sub) => install_javascript(vm, namespace, sub)?,
            _ => {}
        }
    }
    Ok(())
}

/// Collects every function and class schema reachable from `exports` in declaration order.
pub fn collect_schema(exports: &'static [Export], out: &mut ModuleSchema) {
    for item in exports {
        match item {
            Export::Function {
                schema: Some(schema),
                ..
            } => out.functions.push(schema),
            Export::Class {
                schema: Some(schema),
                ..
            } => out.classes.push(schema),
            Export::Group(sub) => collect_schema(sub, out),
            _ => {}
        }
    }
}

/// Static descriptor of a native module exported to Python, JavaScript, or both.
#[derive(Clone, Copy, Debug)]
pub struct Module {
    /// Python module name (e.g. `"_jit"`), if exported to Python.
    pub py: Option<&'static str>,
    /// JavaScript internal specifier (e.g. `"internal:jit"`), if exported to JavaScript.
    pub js: Option<&'static str>,
    /// Module docstring.
    pub doc: Option<&'static str>,
    /// Export list in namespace order.
    pub exports: &'static [Export],
    /// Generated Python module initializer thunk.
    pub init_py: Option<fn(&mut VmThread) -> PyResult<Value>>,
    /// Generated JavaScript module initializer thunk.
    pub init_js: Option<fn(&mut VmThread) -> PyResult<Value>>,
}

impl Module {
    /// Builds the Python module described by `self`.
    ///
    /// # Errors
    /// Raises `SystemError` if the module has no Python name, and propagates allocation or
    /// class installation failures.
    pub fn build_python(&'static self, vm: &mut VmThread) -> PyResult<Value> {
        let Some(module_name) = self.py else {
            return Err(vm.rt.raise(Exc::SystemError, "native module has no Python export"));
        };
        rooted(vm, 1, |vm, roots| {
            let name = intern::intern_static(&mut vm.rt, module_name)?;
            let module = crate::module::new(&mut vm.rt, name)?;
            let value = module.value(&vm.rt);
            roots.set(0, value);
            if let Some(doc) = self.doc {
                let namespace = crate::module::namespace(module);
                let doc_key = intern::intern_static(&mut vm.rt, "__doc__")?;
                let doc_val = string::from_str(&mut vm.rt, doc)?;
                dict::setitem(&mut vm.rt, namespace, doc_key, doc_val)?;
            }
            install_python(vm, value, self.exports)?;
            Ok(value)
        })
    }

    /// Builds the JavaScript namespace dict described by `self`.
    ///
    /// # Errors
    /// Propagates allocation or class installation failures.
    pub fn build_javascript(&'static self, vm: &mut VmThread) -> PyResult<Value> {
        rooted(vm, 1, |vm, roots| {
            let value = dict::new(&mut vm.rt)?;
            roots.set(0, value);
            let namespace = Gc::<Dict>::exact(value).expect("a fresh dict");
            install_javascript(vm, namespace, self.exports)?;
            Ok(value)
        })
    }

    /// Registers both the Python module and the JavaScript internal namespace on `vm`.
    pub fn register(&'static self, vm: &mut VmThread) {
        if let (Some(name), Some(init)) = (self.py, self.init_py) {
            crate::import::register_native(vm, name, init);
        }
        if let (Some(specifier), Some(init)) = (self.js, self.init_js) {
            crate::js_runtime::register_internal(vm, specifier, init);
        }
    }

    /// Collects the compile-time [`ModuleSchema`] of all functions and classes in this module.
    #[must_use]
    pub fn schema(&'static self) -> ModuleSchema {
        let mut schema = ModuleSchema {
            py_name: self.py,
            js_name: self.js,
            doc: self.doc,
            functions: Vec::new(),
            classes: Vec::new(),
        };
        collect_schema(self.exports, &mut schema);
        schema
    }
}

/// Builds a static `&[Export]` slice from `#[native]` function names and class types.
///
/// ```ignore
/// pub(super) static EXPORTS: &[Export] = exports![on, off, Trace];
/// ```
#[macro_export]
macro_rules! native_exports {
    ($($($seg:ident)::+),* $(,)?) => {
        &[$($($seg)::+::EXPORT),*]
    };
}

/// Declares a static [`Module`](crate::binding::Module) together with its Python and
/// JavaScript initializer functions from one list of submodule export tables.
///
/// ```ignore
/// native_module! {
///     /// Inspect and control x2's JIT and baseline tiers.
///     pub(crate) static JIT = { py: "_jit", js: "internal:jit" };
///     exports: [baseline::EXPORTS, control::EXPORTS, trace::EXPORTS],
/// }
/// ```
#[macro_export]
macro_rules! native_module {
    (
        $(#[doc = $doc:literal])*
        $vis:vis static $name:ident = { py: $py:literal, js: $js:literal };
        exports: [$($group:expr),* $(,)?] $(,)?
    ) => {
        $(#[doc = $doc])*
        $vis static $name: $crate::binding::Module = {
            fn init_py(vm: &mut $crate::VmThread) -> $crate::binding::PyResult<$crate::binding::Value> {
                $name.build_python(vm)
            }
            fn init_js(vm: &mut $crate::VmThread) -> $crate::binding::PyResult<$crate::binding::Value> {
                $name.build_javascript(vm)
            }
            const DOC_TEXT: &str = concat!($($doc, "\n"),*);
            $crate::binding::Module {
                py: ::core::option::Option::Some($py),
                js: ::core::option::Option::Some($js),
                doc: if DOC_TEXT.is_empty() {
                    ::core::option::Option::None
                } else {
                    ::core::option::Option::Some(DOC_TEXT.trim_ascii())
                },
                exports: &[$($crate::binding::Export::Group($group)),*],
                init_py: ::core::option::Option::Some(init_py),
                init_js: ::core::option::Option::Some(init_js),
            }
        };
    };
}
