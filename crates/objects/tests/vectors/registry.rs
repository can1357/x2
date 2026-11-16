//! The operation registry: vector operation name → implementation. Each area file under
//! `tests/vectors/areas/` fills it from its `register` function.

#![allow(
    dead_code,
    reason = "area files added by the type owners use what the core area does not"
)]

use std::collections::BTreeMap;

use abi::Value;
use objects::{PyResult, Rt};

use crate::areas::AREAS;
use crate::helpers::call_method;

/// A vector operation: the decoded arguments in, the result or a raised exception out.
pub type OpFn = fn(&mut Rt, &[Value]) -> PyResult<Value>;

/// How an operation runs.
#[derive(Clone, Copy, Debug)]
pub enum Action {
    /// A function of the arguments.
    Function(OpFn),
    /// `args[0].<method>(*args[1..])`.
    Method(&'static str),
}

/// One registered operation.
#[derive(Clone, Copy, Debug)]
pub struct Op {
    /// Number of arguments every record carries.
    pub arity: usize,
    /// What runs.
    pub action: Action,
    /// The area file that registered it.
    pub area: &'static str,
}

impl Op {
    /// Runs the operation on decoded arguments.
    pub fn run(&self, rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
        match self.action {
            Action::Function(function) => function(rt, args),
            Action::Method(method) => call_method(rt, args[0], method, &args[1..]),
        }
    }
}

/// Every registered operation, plus the registration conflicts found.
#[derive(Debug, Default)]
pub struct Registry {
    ops: BTreeMap<&'static str, Op>,
    conflicts: Vec<String>,
    area: &'static str,
}

impl Registry {
    /// Registers operation `name` with `arity` arguments, implemented by `function`.
    pub fn add(&mut self, name: &'static str, arity: usize, function: OpFn) {
        self.insert(name, arity, Action::Function(function));
    }

    /// Registers operation `name` as the method call `args[0].method(*args[1..])`.
    pub fn add_method(&mut self, name: &'static str, arity: usize, method: &'static str) {
        self.insert(name, arity, Action::Method(method));
    }

    fn insert(&mut self, name: &'static str, arity: usize, action: Action) {
        let op = Op {
            arity,
            action,
            area: self.area,
        };
        if let Some(previous) = self.ops.insert(name, op) {
            self.conflicts.push(format!(
                "operation {name:?} is registered by both areas/{}.rs and areas/{}.rs",
                previous.area, self.area
            ));
        }
    }

    /// The implementation of `name`.
    pub fn get(&self, name: &str) -> Option<&Op> {
        self.ops.get(name)
    }

    /// Operations registered twice.
    pub fn conflicts(&self) -> &[String] {
        &self.conflicts
    }

    /// The registry every area file contributes to.
    pub fn collect() -> Self {
        let mut registry = Self::default();
        for &(area, register) in AREAS {
            registry.area = area;
            register(&mut registry);
        }
        registry
    }
}
