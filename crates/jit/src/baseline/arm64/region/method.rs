//! The only call admitted to a numeric CFG is a non-coercive, leaf `Math.imul`.
//! Recognize its complete narrow method window. The preheader resolves the actual
//! bindings; the fused operation still stages the exact boxed operands in the VM frame.
use super::*;

pub(super) fn name_is(value: Value, name: &[u8]) -> bool {
    Gc::<Str>::exact(value).is_some_and(|s| objects::string::narrow_units(&s) == Some(name))
}

#[derive(Clone, Copy)]
pub(super) enum Input32 {
    Slot(usize),
    Constant(Value), // an immediate integer; includes full unsigned 32-bit constants
}
impl Input32 {
    fn decode(input: &Input<'_>, ins: Ins, dst: usize) -> Option<Self> {
        if ins.a() != dst {
            return None;
        }
        Some(match ins.op()? {
            Op::MOVE if ins.d() < input.code.framesize() => Self::Slot(ins.d()),
            Op::LOAD_SMALLINT => Self::Constant(Value::int(ins.sd() as i64)?),
            Op::LOAD_CONST => {
                let v = *input.code.consts().get(ins.d())?;
                if !v.is_int() {
                    return None;
                }
                Self::Constant(v)
            }
            _ => return None,
        })
    }
    fn reads(self) -> u64 {
        match self {
            Self::Slot(s) => 1 << s,
            Self::Constant(_) => 0,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Imul {
    pub(super) binding: usize,
    pub(super) deferred_window: bool,
    pub(super) global_site: usize,
    pub(super) attr_site: usize,
    pub(super) global: usize,
    pub(super) window: usize, // receiver; function is at window-2
    pub(super) dst: usize,
    pub(super) args: [Input32; 2],
}
impl Imul {
    pub(super) fn reads(self) -> u64 {
        self.args[0].reads() | self.args[1].reads()
    }
    pub(super) fn stages(self) -> u64 {
        (1 << self.global) | (1 << (self.window - 2)) | (7 << self.window)
    }
}

pub(super) fn recognize(input: &Input<'_>, pc: usize) -> Option<(usize, Imul)> {
    let words = input.canon.get(pc..pc.checked_add(6)?)?;
    let (g, method, call) = (words[0], words[1], words[4]);
    if g.op()? != Op::LOAD_GLOBAL
        || method.op()? != Op::JS_LOAD_METHOD
        || call.op()? != Op::CALL_METHOD
        || method.b() != g.a()
        || call.b() != method.a() + 2
        || call.c() != 2
        || !name_is(input.code.global_sites().get(g.d())?.name, b"Math")
        || !name_is(input.code.attr_sites().get(method.c())?.name, b"imul")
        || !input.code.call_kwnames(words[5].bits() as usize).is_none()
    {
        return None;
    }
    let window = call.b();
    let slots = input.code.framesize().min(super::MASK_SLOTS);
    if window + 2 >= slots
        || call.a() >= slots
        || g.a() >= slots
        || g.a() < input.code.nlocals()
        || method.a() < input.code.nlocals()
    {
        return None;
    }
    let m = Imul {
        binding: 0,
        deferred_window: false,
        global_site: g.d(),
        attr_site: method.c(),
        global: g.a(),
        window,
        dst: call.a(),
        args: [
            Input32::decode(input, words[2], window + 1)?,
            Input32::decode(input, words[3], window + 2)?,
        ],
    };
    (m.stages() & ((1 << m.dst) | m.reads()) == 0).then_some((pc + 6, m))
}

/// Guard ordinary property lookup, *not* just the native payload. An own expando,
/// different prototype or class getter can make `.length` observable guest code.
/// No live span has been borrowed when this preheader helper runs.
/// # Safety
/// The generated prologue supplies the running frame, property site and initialized slot.
pub(super) unsafe extern "C" fn bind_length(
    th: *mut Thread,
    base: *const Value,
    kbase: *const Value,
    slot: usize,
    site: usize,
) -> u32 {
    unsafe {
        let value = base.add(slot).read();
        let Some(view) = buffers::typed_array(&value) else {
            return 0;
        };
        if view.flags()
            & (buffers::VIEW_PROTOTYPE | buffers::VIEW_PENDING | buffers::VIEW_LENGTH_TRACKING)
            != 0
        {
            return 0;
        }
        let code = vm::code::running_code_at(kbase);
        let rt = objects::Rt::from_thread_ref(th);
        u32::from(
            vm::js_runtime::typed_array::metadata_plan(rt, value, code.attr_name(site)).is_some(),
        )
    }
}
