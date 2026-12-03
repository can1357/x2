//! Classes: every `JavaScript` class is a real Python type built by `__build_class__`.
//!
//! ```text
//! [base = <extends expression>]
//! MAKE_CELL <inner name>                      when methods capture it (super, own name)
//! window: LOAD_BUILD_CLASS, <class body function>, "Name", [base];  CALL → class
//! <inner name> = class
//! [<static initializer>(class)]               static fields and static blocks, in order
//! ```
//!
//! The class body unit (namespace in slot 0) stores the methods and accessors (`OPTIMIZED |
//! JS | METHOD | JS_THIS`, `this` in slot 0: a method call's receiver or the first argument
//! a Python caller or `property` passes, `undefined` for a plain JS call of one taken off
//! its object), accessor pairs as `property(getter, setter)`, static methods wrapped in
//! `classmethod` (when they use `this`, which is then the class) or `staticmethod`, and
//! `__init__`: the constructor, or a synthesized one. A constructor runs the instance field
//! initializers and parameter properties at entry (base class) or right after `super(…)`
//! returns (derived class). An explicit object result replaces the original receiver.
//!
//! `super(…)` and `super.m(…)` load `super`, the class (the inner name binding, captured
//! as a cell) and `this` into a three-slot window for `LOAD_SUPER_METHOD`/`LOAD_SUPER_ATTR`
//! in their two-argument form, so lookups follow the real MRO for `JavaScript` and Python
//! base classes alike. `super(…)` finds the base constructor (`__init__`) by Python's MRO;
//! a member `super.m` by `JavaScript`'s lookup (`SUPER_JS`: the JS prototype chain, with
//! statics kept outside the namespace and builtins' dict prototypes, and `this` for every
//! callee that takes it). A computed `super[k]` is `JsControl(SuperGet, class, this, k)`.
//! `super[k](…)` and `super.m(...a)` call the member found with `this` as `o[k](…)` does:
//! `.call(this, …)`, `.apply(this, [...a])`.

use abi::Op;
use compiler::build::{Count, Flags, Reg};
use compiler::opflags::{
    JS_BR_CMP_SEQ, JsControlOp, JsPrivateOp, RAISE_EXC, RAISE_JS, SUPER_JS, SUPER_TWO_ARGS,
};
use compiler::{Constant, Intrinsic};

use super::expr::{Item, Key, prop_name, static_key};
use super::{Body, Callee, ClassRef, Cx, FunctionHead, Storage};
use crate::ast::{
    CallArg, ClassExpr, ClassMember, Expr, MemberProp, MethodKind, Param, PropKey, Span, Stmt,
};
use crate::scope::{BindingId, BlockKey, FuncId};

/// `LOAD_SUPER_*` X of a member `super.name`: `JavaScript`'s lookup.
const SUPER_MEMBER: u32 = SUPER_TWO_ARGS | SUPER_JS;
/// `LOAD_SUPER_*` X of the base constructor `super(…)` calls: Python's MRO, which holds
/// `__init__`.
const SUPER_INIT: u32 = SUPER_TWO_ARGS;

impl<'a> Cx<'a> {
    /// A class expression into `dst`, named `name` when anonymous.
    pub(crate) fn class_expr_to(&mut self, class: &'a ClassExpr<'a>, dst: Reg, name: &'a str) {
        let class = ClassRef {
            span: class.span,
            name: class.name.unwrap_or(name),
            source_name: class.name,
            super_class: class.super_class,
            members: class.members,
        };
        self.class_to(class, dst);
    }

    /// Creates `class` into `dst` and binds its inner name.
    pub(crate) fn class_to(&mut self, class: ClassRef<'a>, dst: Reg) {
        let t = self.t;
        let Some(info) = t.classes.get(&class.span.start) else {
            self.fail("internal error: unanalyzed class", class.span);
            return;
        };
        let location = self.set_loc(class.span);
        let base = class.super_class.map(|super_class| {
            let reg = self.alloc();
            self.expr_to(super_class, reg);
            reg
        });
        self.enter_block(BlockKey::Class(class.span.start), &[]);
        // Every evaluation of the class makes new private names: one environment for its
        // instance names and one for its static names, which each name's binding holds.
        // The instance environment stays in a register until the class exists, which then
        // gives its instances fields for the names (`JsPrivateOp::Bind`).
        let mut instance_environment = None;
        for is_static in [false, true] {
            let mut placement = info.privates.iter().filter(|private| private.is_static == is_static).peekable();
            if placement.peek().is_none() {
                continue;
            }
            let names = placement.map(|private| self.str_const(&format!("#{}", private.name))).collect();
            let environment = self.alloc();
            self.load_const(environment, Constant::Tuple(names));
            self.private_op(JsPrivateOp::Environment, 0, &[environment], environment);
            for private in info.privates.iter().filter(|private| private.is_static == is_static) {
                self.store_binding(private.binding, environment);
            }
            if is_static {
                self.free_reg(environment);
            } else {
                instance_environment = Some(environment);
            }
        }
        self.classes.push(info.binding);
        let mut window = self.regs().open_call();
        let callee = window.callee();
        let site = self.e().global_site("__build_class__");
        self.e().ad(Op::LOAD_BUILD_CLASS, callee, site);
        let body = self.regs().call_arg(&mut window);
        self.make_function(info.body, class.name, Body::Class(class), body, class.span);
        let name = self.regs().call_arg(&mut window);
        self.load_str(name, class.name);
        if let Some(base) = base {
            let slot = self.regs().call_arg(&mut window);
            self.e().ad(Op::MOVE, slot, base);
        }
        let site = self.e().call_site(None);
        let start = window.base();
        let count = Count(window.args());
        self.e().abcx(Op::CALL, dst, start, count, site);
        self.regs().close_call(window);
        if let Some(environment) = instance_environment {
            let bound = self.alloc();
            self.private_op(JsPrivateOp::Bind, 0, &[dst, environment], bound);
            self.free_reg(bound);
            self.free_reg(environment);
        }
        self.store_binding(info.binding, dst);
        for member in class.members {
            if let ClassMember::Method {
                key: PropKey::Private(name),
                kind,
                is_static: true,
                span,
                ..
            } = member
            {
                self.set_loc(*span);
                self.define_private_method(class, dst, name, *kind, span.start);
            }
        }
        if let Some(static_init) = info.static_init {
            let function = self.alloc();
            self.make_function(
                static_init,
                "<static_initializer>",
                Body::StaticInit(class),
                function,
                class.span,
            );
            let result = self.alloc();
            self.call_with(Callee::Reg(function), &[dst], result);
            self.free_reg(result);
            self.free_reg(function);
        }
        self.classes.pop();
        if let Some(base) = base {
            self.free_reg(base);
        }
        self.e().set_location(location);
    }

    // ── class body ─────────────────────────────────────────────────────────────

    /// The class body unit: methods, accessors, static methods and `__init__`. A body with
    /// static methods or accessors returns their dict, which class creation distributes.
    #[allow(
        clippy::cognitive_complexity,
        reason = "one arm per syntax form keeps each construct's lowering in one place"
    )]
    pub(crate) fn class_body(&mut self, class: ClassRef<'a>) {
        let t = self.t;
        let info = &t.classes[&class.span.start];
        // Computed fields and computed `this[key] = …` writes each size one inline pair.
        let computed_fields = usize::from(info.computed_fields)
            + t.computed_attributes.get(&info.body).map_or(0, Vec::len);

        // type_new deduplicates these names across the bases. Computed fields carry a
        // separate size hint: evaluating their keys here could run user code.
        let mut names = t.static_attributes.get(&info.body).cloned().unwrap_or_default();
        names.sort_unstable_by(|a, b| a.as_py_str().as_bytes().cmp(b.as_py_str().as_bytes()));
        let names = names
            .into_iter()
            .map(|name| self.e().constant(Constant::Str(name)))
            .collect();
        let attributes = self.alloc();
        self.load_const(attributes, Constant::Tuple(names));
        let name = self.e().name("__static_attributes__");
        self.e().ad(Op::STORE_NAME, attributes, name);
        self.free_reg(attributes);

        // Static methods and accessors gather in their own dict, which the body returns and
        // class creation distributes (`js_runtime::class_prototype::mark_class`): a static
        // and an instance member may share a key, and no member key can replace the table.
        let has_statics = class.members.iter().any(|member| {
            matches!(member, ClassMember::Method { is_static: true, key, .. } if !matches!(key, PropKey::Private(_)))
        });
        let statics = has_statics.then(|| {
            let statics = self.regs().reserve(if computed_fields == 0 { 1 } else { 2 });
            self.e().abc(Op::BUILD_DICT, statics, statics, Count(0));
            statics
        });
        let mut accessors_done = Vec::new();
        for member in class.members {
            let ClassMember::Method {
                key,
                kind,
                is_static,
                params,
                body,
                span,
                ..
            } = member
            else {
                continue;
            };
            self.set_loc(*span);
            if let PropKey::Private(private) = key {
                // The function the class installs under its private name.
                let label = match kind {
                    MethodKind::Method => format!("#{private}"),
                    MethodKind::Get => format!("get #{private}"),
                    MethodKind::Set => format!("set #{private}"),
                };
                let value = self.alloc();
                let func = t.func_of.at(span.start);
                self.make_function(func, &label, Body::Function { head: FunctionHead::Method(key, *kind), params, body }, value, *span);
                self.store_binding(info.private_fns.at(span.start), value);
                self.free_reg(value);
                continue;
            }
            let name = static_key(key);
            if *kind == MethodKind::Method {
                let func = t.func_of.at(span.start);
                let value = self.alloc();
                let label = name.as_deref().unwrap_or("<computed>");
                self.make_function(func, label, Body::Function { head: FunctionHead::Method(key, *kind), params, body }, value, *span);
                if *is_static {
                    self.wrap_static(func, value);
                }
                self.store_member(key, name.as_deref(), value, statics.filter(|_| *is_static));
                self.free_reg(value);
                continue;
            }
            if let Some(name) = &name {
                let entry = (*is_static, name.clone());
                if accessors_done.contains(&entry) {
                    continue;
                }
                accessors_done.push(entry);
            }
            let (getter, setter) = match &name {
                Some(name) => accessor_pair(class.members, name, *is_static),
                None if *kind == MethodKind::Get => (Some(member), None),
                None => (None, Some(member)),
            };
            let pair = self.regs().reserve(2);
            for (slot, accessor, prefix) in [(pair, getter, "get"), (pair.offset(1), setter, "set")] {
                match accessor {
                    Some(ClassMember::Method {
                        params, body, span, key, kind, ..
                    }) => {
                        let func = t.func_of.at(span.start);
                        let label = match &name {
                            Some(name) => format!("{prefix} {name}"),
                            None => "<computed>".into(),
                        };
                        self.make_function(func, &label, Body::Function { head: FunctionHead::Method(key, *kind), params, body }, slot, *span);
                    }
                    _ => {
                        self.e().ad(Op::LOAD_NONE, slot, ());
                    }
                }
            }
            let property = self.alloc();
            self.call_with(Callee::Global("property"), &[pair, pair.offset(1)], property);
            self.store_member(key, name.as_deref(), property, statics.filter(|_| *is_static));
            self.free_reg(property);
            self.regs().release_to(pair);
        }
        let explicit = class.members.iter().find_map(|member| match member {
            ClassMember::Constructor { params, body, span } => {
                Some((&params[..], &body[..], *span))
            }
            _ => None,
        });
        let span = explicit.map_or(class.span, |(_, _, span)| span);
        let init = self.alloc();
        self.make_function(
            info.ctor,
            "__init__",
            Body::Ctor {
                class,
                explicit: explicit.map(|(params, body, _)| (params, body)),
            },
            init,
            span,
        );
        let name = self.e().name("__init__");
        self.e().ad(Op::STORE_NAME, init, name);
        self.free_reg(init);
        // A body returns its statics, its computed-field count, or both. The common
        // cases need no wrapper and no JS-visible property holds VM metadata.
        let computed = computed_fields as i64;
        if let Some(statics) = statics {
            if computed != 0 {
                self.load_int(statics.offset(1), computed);
                self.e().abc(Op::BUILD_TUPLE, statics, statics, Count(2));
            }
            self.e().ad(Op::RETURN, statics, ());
            self.regs().release_to(statics);
        } else if computed != 0 {
            let count = self.alloc();
            self.load_int(count, computed);
            self.e().ad(Op::RETURN, count, ());
            self.free_reg(count);
        }
    }

    /// Wraps the static method in `R[value]`: `classmethod` when it uses `this` (the class),
    /// else `staticmethod`.
    fn wrap_static(&mut self, func: FuncId, value: Reg) {
        let wrapper = if self.t.funcs[func].this_binding.is_some() {
            "classmethod"
        } else {
            "staticmethod"
        };
        self.call_with(Callee::Global(wrapper), &[value], value);
    }

    /// Stores `R[value]` in the class namespace under `key`, or for a static member in the
    /// dict `statics` as an own data entry (`JsObjectDefine`, so no setter inherited from
    /// `Object.prototype` runs).
    fn store_member(&mut self, key: &'a PropKey<'a>, name: Option<&str>, value: Reg, statics: Option<Reg>) {
        if let Some(statics) = statics {
            let args = self.regs().reserve(2);
            match (key, name) {
                (PropKey::Computed(key), _) => self.expr_to(key, args),
                (_, name) => self.load_str(args, name.unwrap_or_default()),
            }
            self.load_int(args.offset(1), 0);
            let result = self.alloc();
            self.call_with(
                Callee::Intrinsic(Intrinsic::JsObjectDefine),
                &[statics, args, value, args.offset(1)],
                result,
            );
            self.free_reg(result);
            self.regs().release_to(args);
            return;
        }
        match (key, name) {
            (PropKey::Computed(key), _) => {
                // `JS_SET_ELEM` keeps a symbol key a symbol (the VM converts other keys).
                let raw = self.expr(key);
                let namespace = self.alloc();
                self.e().ad(Op::LOAD_LOCALS, namespace, ());
                self.set_elem(value, namespace, raw.reg);
                self.free_reg(namespace);
                self.free(raw);
            }
            (_, name) => {
                let name = self.e().name(name.unwrap_or_default());
                self.e().ad(Op::STORE_NAME, value, name);
            }
        }
    }

    // ── constructor and static initializer ─────────────────────────────────────

    /// The constructor unit's body.
    pub(crate) fn ctor_body(
        &mut self,
        func: FuncId,
        class: ClassRef<'a>,
        explicit: Option<(&'a [Param<'a>], &'a [Stmt<'a>])>,
    ) {
        let params = explicit.map_or(&[][..], |(params, _)| params);
        self.bind_new_target(func);
        if class.super_class.is_some()
            && let Some(this) = self.t.this_of(func)
        {
            let initial = self.regs().reserve(2);
            let called = initial.offset(1);
            self.load_binding_to(this, initial);
            self.load_const(called, Constant::Bool(false));
            self.u().ctor_initial = Some((initial, called));
            let shared = self.t.funcs[func].super_state;
            if let Some((shared_initial, shared_called)) = shared {
                // An arrow of this constructor calls `super(…)` in its own frame: it reads
                // the receiver and the running flag from these cells.
                self.u().ctor_state = Some((shared_initial, shared_called));
                self.store_binding(shared_initial, initial);
                self.store_binding(shared_called, called);
            }
            match self.storage(this) {
                Storage::Slot(slot) => self.e().ad(Op::DELETE_LOCAL, slot, ()),
                Storage::Cell(cell) => self.e().ad(Op::DELETE_CELL, cell, ()),
                Storage::Global | Storage::Namespace(_) => {
                    unreachable!("constructor receiver is local")
                }
            };
        }
        self.function_entry(func, params);
        if let Some((_, body)) = explicit {
            self.hoist_functions(body);
        }
        if class.super_class.is_none() {
            self.init_instance(class, params, func);
        } else if explicit.is_some() {
            self.u().ctor_class = Some((class, params, func));
        } else if let Some(args) = self.t.funcs[func].rest {
            self.super_init_rest(args);
            self.init_instance(class, params, func);
        }
        if let Some((_, body)) = explicit {
            self.stmts(body);
        }
    }

    /// Finishes the JS constructor's explicit or implicit return after any cleanup.
    pub(crate) fn ctor_return(&mut self, result: Option<Reg>) {
        let intrinsic = Callee::Intrinsic(Intrinsic::JsConstructorResult);
        let Some((initial, _)) = self.unit().ctor_initial else {
            if let Some(result) = result {
                // A base constructor ignores primitive returns, even via Python's `__init__`.
                let none = self.alloc();
                self.e().ad(Op::LOAD_NONE, none, ());
                self.call_with(intrinsic, &[none, result], result);
                self.e().ad(Op::RETURN, result, ());
                self.free_reg(none);
            } else {
                self.e().ad(Op::RETURN_NONE, (), ());
            }
            return;
        };
        if let Some(result) = result {
            let implicit = self.label();
            self.branch_undefined(result, true, implicit);
            // Before `super()`, only an explicit object may return without accessing `this`.
            self.call_with(intrinsic, &[result], result);
            self.e().ad(Op::RETURN, result, ());
            self.bind(implicit);
        }
        let this = self.t.this_of(self.func()).expect("derived receiver");
        let receiver = self.load_binding(this);
        let unchanged = self.label();
        self.e().abcx(
            Op::JS_BR_CMP,
            receiver.reg,
            initial,
            Flags((JS_BR_CMP_SEQ << 1) | 1),
            unchanged,
        );
        self.e().ad(Op::RETURN, receiver.reg, ());
        self.bind(unchanged);
        // A normal Python call of this class still has a None-returning `__init__`.
        self.e().ad(Op::RETURN_NONE, (), ());
        self.free(receiver);
    }

    /// Defines parameter property names before fields, then writes the constructor's arguments.
    fn init_instance(&mut self, class: ClassRef<'a>, params: &'a [Param<'a>], ctor: FuncId) {
        let Some(this) = self.t.this_of(self.func()) else {
            return;
        };
        let mut properties = params.iter().filter_map(|param| param.prop_assign);
        if let Some(first) = properties.next() {
            let undefined = self.alloc();
            self.load_undefined(undefined);
            let object = self.load_binding(this);
            for name in std::iter::once(first).chain(properties) {
                self.set_prop(undefined, object.reg, name);
            }
            self.free(object);
            self.free_reg(undefined);
        }
        let private_methods = class.members.iter().any(|member| {
            matches!(
                member,
                ClassMember::Method {
                    key: PropKey::Private(_),
                    is_static: false,
                    ..
                }
            )
        });
        if private_methods {
            let object = self.load_binding(this);
            for member in class.members {
                if let ClassMember::Method {
                    key: PropKey::Private(name),
                    kind,
                    is_static: false,
                    span,
                    ..
                } = member
                {
                    self.set_loc(*span);
                    self.define_private_method(class, object.reg, name, *kind, span.start);
                }
            }
            self.free(object);
        }
        for member in class.members {
            if let ClassMember::Field {
                key,
                is_static: false,
                value,
                span,
            } = member
            {
                self.set_loc(*span);
                self.init_field(class, this, key, value.as_ref());
            }
        }
        let t = self.t;
        for (param, &binding) in params.iter().zip(&t.funcs[ctor].params) {
            if let Some(name) = &param.prop_assign {
                self.set_loc(param.span);
                let value = self.load_binding(binding);
                let object = self.load_binding(this);
                self.set_prop(value.reg, object.reg, name);
                self.free(object);
                self.free(value);
            }
        }
    }

    /// The binding holding the private environment of the name `#name` that `class`
    /// declares, and the name's slot in it.
    fn private_binding(&self, class: ClassRef<'a>, name: &str) -> (BindingId, u32) {
        let binding = self.t.classes[&class.span.start]
            .privates
            .iter()
            .find_map(|private| (*private.name == *name).then_some(private.binding))
            .expect("scope analysis declares every private name of the class");
        (binding, self.t.private_slots[&binding].index)
    }

    /// Installs the private method or accessor `#name` of `class` (`kind`, the member at
    /// `start`) on `R[object]`: an instance, or the class for a static one.
    fn define_private_method(
        &mut self,
        class: ClassRef<'a>,
        object: Reg,
        name: &str,
        kind: MethodKind,
        start: u32,
    ) {
        let (binding, slot) = self.private_binding(class, name);
        let brand = self.load_binding(binding);
        let function = self.load_binding(self.t.classes[&class.span.start].private_fns.at(start));
        let op = match kind {
            MethodKind::Method => JsPrivateOp::Method,
            MethodKind::Get => JsPrivateOp::Getter,
            MethodKind::Set => JsPrivateOp::Setter,
        };
        let result = self.alloc();
        self.private_op(op, slot, &[object, brand.reg, function.reg], result);
        self.free_reg(result);
        self.free(function);
        self.free(brand);
    }

    /// Defines field `key` of `class` on `this` from `value` (or `undefined`).
    fn init_field(
        &mut self,
        class: ClassRef<'a>,
        this: BindingId,
        key: &'a PropKey<'a>,
        value: Option<&'a Expr<'a>>,
    ) {
        let computed = match key {
            PropKey::Computed(key) => Some(self.expr(key)),
            _ => None,
        };
        let item = self.alloc();
        match value {
            Some(value) => self.expr_named(value, item, prop_name(key)),
            None => self.load_undefined(item),
        }
        let object = self.load_binding(this);
        if let (None, PropKey::Private(name)) = (&computed, key) {
            let (binding, slot) = self.private_binding(class, name);
            let brand = self.load_binding(binding);
            let result = self.alloc();
            self.private_op(JsPrivateOp::Field, slot, &[object.reg, brand.reg, item], result);
            self.free_reg(result);
            self.free(brand);
        } else if let Some(key) = &computed {
            // A field is `CreateDataPropertyOrThrow`: the own property is defined without
            // consulting the prototype chain, so a base class's accessor or read-only member
            // of that name is shadowed instead of run or obeyed (`JsObjectDefine`, bit 3).
            let flags = self.alloc();
            self.load_int(flags, 8);
            let result = self.alloc();
            self.call_with(Callee::Intrinsic(Intrinsic::JsObjectDefine), &[object.reg, key.reg, item, flags], result);
            self.free_reg(result);
            self.free_reg(flags);
        } else {
            self.define_field(item, object.reg, &static_key(key).unwrap_or_default());
        }
        self.free(object);
        self.free_reg(item);
        if let Some(key) = computed {
            self.free(key);
        }
    }

    /// The static initializer unit's body: static fields and blocks in source order.
    pub(crate) fn static_init_body(&mut self, class: ClassRef<'a>) {
        let func = self.func();
        self.function_entry(func, &[]);
        let Some(this) = self.t.this_of(func) else {
            return;
        };
        for member in class.members {
            match member {
                ClassMember::Field {
                    key,
                    is_static: true,
                    value,
                    span,
                } => {
                    self.set_loc(*span);
                    self.init_field(class, this, key, value.as_ref());
                }
                ClassMember::StaticBlock(body, span) => {
                    self.set_loc(*span);
                    self.scoped(BlockKey::Static(span.start), body);
                }
                _ => {}
            }
        }
    }

    // ── super ──────────────────────────────────────────────────────────────────

    /// Stages `super`, the class and `this` in three temporaries above the watermark (then
    /// released) and returns the first, for `LOAD_SUPER_ATTR`/`LOAD_SUPER_METHOD`.
    fn super_window(&mut self, span: Span, initial: Option<Reg>) -> Reg {
        let start = self.alloc();
        self.load_global(start, "super");
        let class = self.alloc();
        let object = self.alloc();
        self.super_operands(class, object, span, initial);
        self.regs().release_to(start);
        start
    }

    /// Loads the class `super` looks past into `R[class]` and the receiver (`initial`, else
    /// `this`) into `R[object]`.
    fn super_operands(&mut self, class: Reg, object: Reg, span: Span, initial: Option<Reg>) {
        if let Some(binding) = self.classes.last().copied() {
            self.load_binding_to(binding, class);
        } else {
            self.fail("'super' keyword unexpected here", span);
            self.load_undefined(class);
        }
        self.super_receiver(object, initial);
    }

    /// Loads the receiver of a `super` member, `initial` else `this`, into `R[dst]`.
    fn super_receiver(&mut self, dst: Reg, initial: Option<Reg>) {
        if let Some(initial) = initial {
            self.e().ad(Op::MOVE, dst, initial);
        } else {
            match self.t.this_of(self.func()) {
                Some(binding) => self.load_binding_to(binding, dst),
                None => self.load_undefined(dst),
            }
        }
    }

    /// `R[dst]` = `super[key]`: stages the class and the receiver (`initial`, else `this`),
    /// evaluates `key`, then reads it ([`Self::super_elem_with`]).
    fn super_elem_to(&mut self, key: &'a Expr<'a>, dst: Reg, span: Span, initial: Option<Reg>) {
        let operands = self.regs().reserve(2);
        self.super_operands(operands, operands.offset(1), span, initial);
        let key = self.expr(key);
        self.super_elem_with(dst, operands, key.reg);
        self.free(key);
        self.regs().release_to(operands);
    }

    /// `R[dst]` = `super[R[key]]` in a method of the class `R[operands]` whose `this` is
    /// `R[operands + 1]`.
    fn super_elem_with(&mut self, dst: Reg, operands: Reg, key: Reg) {
        self.control(JsControlOp::SuperGet, &[operands, operands.offset(1), key], dst);
    }

    /// Reads the `super` member `key` for a compound assignment or update whose receiver
    /// (`this`) is already in `R[object]`.
    pub(crate) fn super_get(&mut self, dst: Reg, object: Reg, key: &Key<'_>, span: Span) {
        match key {
            Key::Name(name) => self.super_attr(dst, name, SUPER_MEMBER, span, Some(object)),
            Key::Reg(key) => {
                let operands = self.regs().reserve(2);
                self.super_operands(operands, operands.offset(1), span, Some(object));
                self.super_elem_with(dst, operands, key.reg);
                self.regs().release_to(operands);
            }
            Key::Private(..) => unreachable!("scope analysis rejects `super.#x`"),
        }
    }

    /// `delete super.prop`, `delete super[key]`: evaluates `this` and the key, then throws
    /// a `ReferenceError` (a super reference is never deletable).
    pub(crate) fn delete_super(&mut self, prop: &'a MemberProp<'a>, span: Span) {
        let location = self.set_loc(span);
        let error = self.alloc();
        if let Some(binding) = self.t.this_of(self.func()) {
            self.load_binding_to(binding, error);
        }
        if let MemberProp::Computed(key) = prop {
            self.expr_discard(key);
        }
        let args = self.regs().reserve(2);
        self.load_global(args, "ReferenceError");
        self.load_str(args.offset(1), "Unsupported reference to 'super'");
        self.call_with(Callee::Intrinsic(Intrinsic::JsNew), &[args, args.offset(1)], error);
        self.regs().release_to(args);
        self.e().abc(Op::RAISE, error, error, Flags(RAISE_EXC | RAISE_JS));
        self.free_reg(error);
        self.e().set_location(location);
    }

    /// `R[dst]` = `super.name` by the lookup `flags` select ([`SUPER_MEMBER`],
    /// [`SUPER_INIT`]).
    fn super_attr(&mut self, dst: Reg, name: &str, flags: u32, span: Span, initial: Option<Reg>) {
        let window = self.super_window(span, initial);
        let site = self.e().attr_site(name);
        self.e()
            .abcx(Op::LOAD_SUPER_ATTR, dst, window, site, Flags(flags));
    }

    /// `super(items…)`: the base constructor, bound, over a list when an item is spread.
    fn super_init_call(&mut self, items: &[Item<'a>], dst: Reg, span: Span, initial: Option<Reg>) {
        if items.iter().any(|item| matches!(item, Item::Spread(_))) {
            let function = self.alloc();
            self.super_attr(function, "__init__", SUPER_INIT, span, initial);
            let window = self.regs().open_call();
            let callee = window.callee();
            self.e().ad(Op::MOVE, callee, function);
            self.finish_plain_call(window, items, dst);
            self.free_reg(function);
        } else {
            self.super_method_items("__init__", SUPER_INIT, items, dst, span, initial);
        }
    }

    /// `super.name(items…)`, none spread, through `LOAD_SUPER_METHOD` with `flags`.
    fn super_method_items(
        &mut self,
        name: &str,
        flags: u32,
        items: &[Item<'a>],
        dst: Reg,
        span: Span,
        initial: Option<Reg>,
    ) {
        let mut window = self.regs().open_call();
        let _ = self.regs().call_arg(&mut window);
        let stage = self.super_window(span, initial);
        let site = self.e().attr_site(name);
        let callee = window.callee();
        self.e().abcx(
            Op::LOAD_SUPER_METHOD,
            callee,
            stage,
            site,
            Flags(flags),
        );
        window.set_method();
        for item in items {
            let slot = self.regs().call_arg(&mut window);
            self.item_to(*item, slot);
        }
        let site = self.e().call_site(None);
        let base = window.base();
        self.e()
            .abcx(Op::CALL_METHOD, dst, base, Count(items.len() as u32), site);
        self.regs().close_call(window);
    }

    /// `super(args)` in a derived constructor: the base class's `__init__`, then this
    /// class's fields and parameter properties.
    pub(crate) fn super_call(&mut self, args: &'a [CallArg<'a>], dst: Reg, span: Span) {
        let location = self.set_loc(span);
        let items = Self::items_of(&[], args);
        let state = self.unit().ctor_initial;
        if let Some((initial, called)) = state {
            // `super(…)` in the constructor itself: its receiver is one of its registers.
            self.super_init_call(&items, dst, span, Some(initial));
            if let Some((_, shared)) = self.unit().ctor_state {
                // An arrow of this constructor may already have run `super(…)`.
                self.load_binding_to(shared, called);
            }
            self.finish_super(initial, called, dst);
        } else if let Some((initial, called)) = self.unit().ctor_state {
            // `super(…)` in an arrow of the constructor: its frame reads the receiver and
            // the running flag from the cells the constructor shares with it.
            let receiver = self.load_binding(initial);
            let running = self.load_binding(called);
            self.super_init_call(&items, dst, span, Some(receiver.reg));
            self.finish_super(receiver.reg, running.reg, dst);
            self.free(running);
            self.free(receiver);
        } else {
            self.super_init_call(&items, dst, span, None);
        }
        if let Some((class, params, ctor)) = self.unit().ctor_class {
            self.init_instance(class, params, ctor);
        }
        self.e().set_location(location);
    }

    /// `super(...args)` of a synthesized derived constructor, `args` its rest parameter.
    fn super_init_rest(&mut self, args: BindingId) {
        let result = self.alloc();
        let function = self.alloc();
        let (initial, called) = self.unit().ctor_initial.expect("derived receiver");
        self.super_attr(function, "__init__", SUPER_INIT, Span::default(), Some(initial));
        let mut window = self.regs().open_call();
        let callee = window.callee();
        self.e().ad(Op::MOVE, callee, function);
        let list = self.regs().call_arg(&mut window);
        self.load_binding_to(args, list);
        let keywords = self.regs().call_arg(&mut window);
        self.e().ad(Op::LOAD_NONE, keywords, ());
        let site = self.e().call_site(None);
        let base = window.base();
        self.e().abcx(Op::CALL_EX, result, base, base, site);
        self.regs().close_call(window);
        self.free_reg(function);
        self.finish_super(initial, called, result);
        self.free_reg(result);
    }

    /// An object returned by a base constructor replaces `this` before derived field writes.
    fn finish_super(&mut self, initial: Reg, called: Reg, result: Reg) {
        let this = self.t.this_of(self.func()).expect("derived receiver");
        self.call_with(
            Callee::Intrinsic(Intrinsic::JsConstructorResult),
            &[initial, result, called],
            result,
        );
        self.store_binding(this, result);
        self.load_const(called, Constant::Bool(true));
        if let Some((_, shared)) = self.unit().ctor_state {
            // An arrow of the constructor reads whether `super()` has run from this cell.
            self.store_binding(shared, called);
        }
    }

    /// `super.prop(items…)`.
    pub(crate) fn super_method_call(
        &mut self,
        prop: &'a MemberProp<'a>,
        items: &[Item<'a>],
        dst: Reg,
        span: Span,
    ) {
        let location = self.set_loc(span);
        let spread = items.iter().any(|item| matches!(item, Item::Spread(_)));
        if let MemberProp::Ident(name) = prop
            && !spread
        {
            self.super_method_items(name, SUPER_MEMBER, items, dst, span, None);
        } else {
            let mut window = self.regs().open_call();
            let function = self.regs().call_arg(&mut window);
            let receiver = self.regs().call_arg(&mut window);
            match prop {
                MemberProp::Ident(name) => self.super_attr(function, name, SUPER_MEMBER, span, None),
                MemberProp::Computed(key) => self.super_elem_to(key, function, span, None),
                MemberProp::Private(_) => unreachable!("scope analysis rejects `super.#x`"),
            }
            self.super_receiver(receiver, None);
            self.finish_this_call(window, items, dst);
        }
        self.e().set_location(location);
    }

    /// `super.prop` as a value.
    pub(crate) fn super_prop_to(&mut self, prop: &'a MemberProp<'a>, dst: Reg, span: Span) {
        let location = self.set_loc(span);
        match prop {
            MemberProp::Ident(name) => self.super_attr(dst, name, SUPER_MEMBER, span, None),
            MemberProp::Private(_) => unreachable!("scope analysis rejects `super.#x`"),
            MemberProp::Computed(key) => self.super_elem_to(key, dst, span, None),
        }
        self.e().set_location(location);
    }
}

/// The getter and setter of a class's accessor pair named `name`.
fn accessor_pair<'a>(
    members: &'a [ClassMember<'a>],
    name: &str,
    is_static: bool,
) -> (Option<&'a ClassMember<'a>>, Option<&'a ClassMember<'a>>) {
    let mut getter = None;
    let mut setter = None;
    for member in members {
        if let ClassMember::Method {
            key,
            kind,
            is_static: member_static,
            ..
        } = member
            && *member_static == is_static
            && !matches!(key, PropKey::Private(_))
            && static_key(key).as_deref() == Some(name)
        {
            match kind {
                MethodKind::Get => getter = Some(member),
                MethodKind::Set => setter = Some(member),
                MethodKind::Method => {}
            }
        }
    }
    (getter, setter)
}
