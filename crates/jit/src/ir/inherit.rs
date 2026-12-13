//! Side traces that inherit their parent exit's sunk objects (jit-ir.md §5.11, LuaJIT
//! `snap_replay`).
//!
//! A side trace whose head runs on its parent's registers does not materialise the exit's sunk
//! objects. The head writes the values they are made of into inherit slots above the exit's
//! top ([`inherit_entries`]); the side trace loads them first thing and replays the objects in
//! its own IR twice. The first copy is named only by snapshot 0 (its slot entries and
//! `S g@k=v~` image entries), so the sink pass always removes it and an exit through snapshot 0
//! materialises exactly the parent's objects. The second copy, made after snapshot 0 (the
//! allocations' snapshot), is what the recording works on: the slot map names it and the
//! image stores the parent delayed are made for real. The sink pass removes it too when it
//! does not escape.

use abi::{Kind, Value};

use crate::ir::ops::{SLOAD_INHERIT, SLOAD_PARENT};
use crate::ir::sunk::SunkTarget;
use crate::ir::{Field, FieldKind, IrBuf, IrError, IrOp, IrRef, IrType, SnapEntry, StoreTarget};
use crate::opt::Opt;
use crate::trace::{BoxType, ExitSnapshot, GenRecord, Loc, RestoreEntry, SunkKind, SunkValue};

/// Whether side traces inherit (both backends' heads write [`inherit_entries`] instead of
/// materialising when [`IrBuf::inherits`] is set).
pub const ENABLED: bool = true;

/// Where a replayed value comes from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Source {
    /// Inherit slot `i` of [`Plan::loads`].
    Load(usize),
    /// Another object of the exit (by its index in [`ExitSnapshot::sunk`]).
    Sunk(u16),
    /// A raw constant of the stored field's type.
    Raw(u64),
}

/// The allocation of a replayed object.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Shape {
    /// `NEWTUPLE n`.
    Tuple(u16),
    /// `NEWLIST n`.
    List(u16),
    /// `NEWITER`: a tuple (else list) iterator over `sequence`.
    Iter {
        /// A tuple iterator.
        tuple: bool,
        /// The iterated sequence.
        sequence: Source,
    },
    /// `NEWFUNC`: a closure of the code constant `code` ([`SunkKind::Function`]).
    Function {
        /// The code constant, rooted by the recording ([`Plan::codes`]).
        code: Value,
        /// The spec constant's int payload.
        spec: i64,
        /// The parent function and the two window values.
        args: [Source; 3],
    },
}

/// One store a replayed object gets right after its allocation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Write {
    /// Item `k` of a tuple or list.
    Item(i64, Source),
    /// A field of an iterator.
    Field(Field, Source),
}

impl Write {
    /// The stored value.
    const fn source(self) -> Source {
        match self {
            Self::Item(_, source) | Self::Field(_, source) => source,
        }
    }

    /// Whether it writes a raw field (which takes a raw constant, never a value).
    fn raw_field(self) -> bool {
        match self {
            Self::Field(field, _) => field.kind() != FieldKind::Val,
            Self::Item(..) => false,
        }
    }
}

/// A replayed object.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Object {
    /// Its allocation.
    shape: Shape,
    /// Its stores, in the exit's replay order.
    writes: Vec<Write>,
}

/// A delayed generator image store of the exit whose value is one of its sunk objects.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct ImageStore {
    /// The generator: inherit slot `i` of [`Plan::loads`].
    generator: usize,
    /// The image slot.
    slot: u16,
    /// The object stored.
    value: u16,
}

/// One value the head writes and the side trace loads.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Load {
    /// The inherit slot (relative to the loop BASE), boxing and parent location: what the head
    /// stores, as for a slot entry.
    pub entry: RestoreEntry,
    /// The type the side trace loads it as (an unchecked `SLOAD`).
    pub ty: IrType,
}

/// How a side trace replays its parent exit's sunk objects ([`plan`]).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Plan {
    /// The inherit slots, from the exit's top up.
    pub loads: Vec<Load>,
    /// The objects, by their index in [`ExitSnapshot::sunk`].
    objects: Vec<Object>,
    /// The allocation order: every object after the ones it stores or iterates.
    order: Vec<u16>,
    /// The delayed image stores naming an object.
    images: Vec<ImageStore>,
    /// The slot entries (relative to the loop BASE) that hold an object.
    slots: Vec<(u32, u16)>,
}

/// Collects inherit slots while a [`Plan`] is built.
struct Loads {
    /// The exit's top: the first inherit slot.
    top: u32,
    /// The objects of the exit.
    count: usize,
    /// The slots so far.
    collected: Vec<Load>,
}

impl Loads {
    /// The source of a value the head boxes as `boxing` from `loc`, loaded as `ty`.
    fn value(&mut self, boxing: BoxType, loc: Loc, ty: IrType) -> Option<Source> {
        if let Loc::Sunk(index) = loc {
            return (usize::from(index) < self.count).then_some(Source::Sunk(index));
        }
        if boxing == BoxType::Wide {
            return None;
        }
        let index = self.collected.len();
        let slot = self.top.checked_add(u32::try_from(index).ok()?)?;
        // An `SLOAD` names its slot in 15 bits.
        if slot >= 0x8000 {
            return None;
        }
        self.collected.push(Load {
            entry: RestoreEntry {
                slot,
                ty: boxing,
                loc,
            },
            ty,
        });
        Some(Source::Load(index))
    }
}

/// The sequence of a sunk iterator over a tuple (else a list).
fn sequence(
    snapshot: &ExitSnapshot,
    loads: &mut Loads,
    tuple: bool,
    value: SunkValue,
) -> Option<Source> {
    if let Loc::Sunk(index) = value.loc {
        let fits = match snapshot.sunk.get(usize::from(index))?.kind {
            SunkKind::Tuple(_) => tuple,
            SunkKind::List(_) => !tuple,
            _ => false,
        };
        return fits.then_some(Source::Sunk(index));
    }
    let want = if tuple { IrType::TUPLE } else { IrType::LIST };
    let BoxType::Ptr(kind) = value.ty else {
        return None;
    };
    if IrType::of_heap_kind(kind) != Some(want) {
        return None;
    }
    loads.value(value.ty, value.loc, want)
}

/// Whether `snapshot` has a wide int, or a generator object or image slot naming a sunk
/// object (an exit writes images without materialising).
fn refused(snapshot: &ExitSnapshot) -> bool {
    let wide = |entry: &RestoreEntry| entry.ty == BoxType::Wide;
    let image = |entry: &RestoreEntry| wide(entry) || matches!(entry.loc, Loc::Sunk(_));
    let generator = |record: &GenRecord| {
        matches!(record.object.loc, Loc::Sunk(_)) || record.slots.iter().any(image)
    };
    snapshot.entries.iter().any(wide) || snapshot.generators.iter().any(generator)
}

/// Visits object `k` after the objects it stores or iterates (`state`: 0 new, 1 on the
/// path, 2 done); `None` on a cycle.
fn visit(objects: &[Object], k: usize, state: &mut [u8], order: &mut Vec<u16>) -> Option<()> {
    match state[k] {
        2 => return Some(()),
        1 => return None,
        _ => {}
    }
    state[k] = 1;
    let object = &objects[k];
    let made_of = match object.shape {
        Shape::Iter { sequence, .. } => vec![sequence],
        Shape::Function { args, .. } => args.to_vec(),
        Shape::Tuple(_) | Shape::List(_) => Vec::new(),
    };
    let stored = object.writes.iter().map(|write| write.source());
    for source in made_of.into_iter().chain(stored) {
        if let Source::Sunk(j) = source {
            visit(objects, usize::from(j), state, order)?;
        }
    }
    state[k] = 2;
    order.push(u16::try_from(k).ok()?);
    Some(())
}

/// How a side trace headed by `snapshot`'s exit replays its sunk objects, when it can.
///
/// Every object is an exact tuple, list, list/tuple iterator or closure (its arguments
/// boxed values or objects) whose stores are items or iterator fields, no value is a wide int, no generator object or image slot entry names an
/// object, and every delayed store that names one is a generator image store of it. `None`
/// also when the exit sinks nothing.
pub fn plan(snapshot: &ExitSnapshot) -> Option<Plan> {
    if snapshot.sunk.is_empty() || refused(snapshot) {
        return None;
    }
    let count = snapshot.sunk.len();
    let mut loads = Loads {
        top: snapshot.top,
        count,
        collected: Vec::new(),
    };
    let mut objects = Vec::with_capacity(count);
    for record in &snapshot.sunk {
        let shape = match record.kind {
            SunkKind::Tuple(n) => Shape::Tuple(n),
            SunkKind::List(n) => Shape::List(n),
            SunkKind::Iter {
                tuple,
                sequence: value,
            } => Shape::Iter {
                tuple,
                sequence: sequence(snapshot, &mut loads, tuple, value)?,
            },
            SunkKind::Function { code, spec, args } => {
                let mut sources = [Source::Raw(0); 3];
                for (source, arg) in sources.iter_mut().zip(args) {
                    let ty = match arg.ty {
                        BoxType::Value => IrType::VAL,
                        BoxType::Ptr(kind) => IrType::of_heap_kind(kind)?,
                        _ => return None,
                    };
                    *source = loads.value(arg.ty, arg.loc, ty)?;
                }
                Shape::Function { code, spec, args: sources }
            }
            _ => return None,
        };
        let mut writes = Vec::with_capacity(record.stores.len());
        for store in &record.stores {
            let source = match (store.ty, store.loc) {
                (None, Loc::Const(bits)) => Source::Raw(bits),
                (None, Loc::Sunk(_)) | (Some(_), _) => {
                    let boxing = store.ty.unwrap_or(BoxType::Value);
                    loads.value(boxing, store.loc, IrType::VAL)?
                }
                (None, _) => return None,
            };
            let write = match (shape, store.target) {
                (Shape::Tuple(n) | Shape::List(n), SunkTarget::Item(k))
                    if (0..i64::from(n)).contains(&k) =>
                {
                    Write::Item(k, source)
                }
                (Shape::Iter { .. }, SunkTarget::Field(field)) if iterator_field(field) => {
                    Write::Field(field, source)
                }
                _ => return None,
            };
            if write.raw_field() != matches!(source, Source::Raw(_)) {
                return None;
            }
            writes.push(write);
        }
        objects.push(Object { shape, writes });
    }
    let mut images = Vec::new();
    for store in snapshot.stores.iter().filter(|store| store.names_sunk()) {
        let (SunkTarget::Item(k), Loc::Sunk(value)) = (store.target, store.value) else {
            return None;
        };
        if matches!(store.object, Loc::Sunk(_)) || usize::from(value) >= count {
            return None;
        }
        // The generator's address, boxed as the `obj` it is.
        let generator = loads.value(BoxType::Ptr(Kind::Obj), store.object, IrType::OBJ)?;
        let Source::Load(generator) = generator else {
            return None;
        };
        images.push(ImageStore {
            generator,
            slot: u16::try_from(k).ok()?,
            value,
        });
    }
    let mut slots = Vec::new();
    for entry in &snapshot.entries {
        if let Loc::Sunk(index) = entry.loc {
            if usize::from(index) >= count {
                return None;
            }
            slots.push((entry.slot, index));
        }
    }
    let mut state = vec![0_u8; objects.len()];
    let mut order = Vec::with_capacity(objects.len());
    for k in 0..objects.len() {
        visit(&objects, k, &mut state, &mut order)?;
    }
    Some(Plan {
        loads: loads.collected,
        objects,
        order,
        images,
        slots,
    })
}

/// Whether `field` is an iterator field a sunk `NEWITER` replays.
const fn iterator_field(field: Field) -> bool {
    matches!(field, Field::SeqItIndex | Field::SeqItSequence)
}

/// Whether a side trace headed by `snapshot`'s exit inherits its sunk objects ([`plan`]).
pub fn inheritable(snapshot: &ExitSnapshot) -> bool {
    plan(snapshot).is_some()
}

/// What the head of a side trace that inherits `snapshot`'s sunk objects writes after its
/// room check, as slot entries.
///
/// They are the inherit slots from the exit's top up (empty when the side
/// trace does not inherit them).
pub fn inherit_entries(snapshot: &ExitSnapshot) -> Vec<RestoreEntry> {
    let Some(plan) = plan(snapshot) else {
        return Vec::new();
    };
    plan.loads.iter().map(|load| load.entry).collect()
}

/// Emits `op` through the optimiser; a dropped instruction yields `NONE_OPERAND`.
fn emit(
    opt: &mut Opt,
    buf: &mut IrBuf,
    op: IrOp,
    t: IrType,
    op1: u16,
    op2: u16,
) -> Result<IrRef, IrError> {
    Ok(opt.emit(buf, op, t, op1, op2)?.r())
}

/// A raw constant of type `t` (a raw field's).
fn raw_constant(buf: &mut IrBuf, t: IrType, bits: u64) -> Result<IrRef, IrError> {
    match t {
        IrType::PTR => buf.kptr(bits),
        IrType::U32 | IrType::U16 | IrType::U8 => buf.k32(t, bits as u32),
        _ => buf.ki64(bits.cast_signed()),
    }
}

/// The items of the fresh tuple (else list) `alloc`.
fn items(opt: &mut Opt, buf: &mut IrBuf, list: bool, alloc: IrRef) -> Result<IrRef, IrError> {
    let (op, field) = if list {
        (IrOp::FLOAD, Field::ListItems)
    } else {
        (IrOp::FREF, Field::TupleItem0)
    };
    emit(opt, buf, op, IrType::PTR, alloc.0, field as u16)
}

/// The ref a store writes for `source`: a loaded value, or the box of an object made so far.
fn value_of(
    opt: &mut Opt,
    buf: &mut IrBuf,
    source: Source,
    loaded: &[IrRef],
    objects: &[IrRef],
) -> Result<IrRef, IrError> {
    match source {
        Source::Load(i) => Ok(loaded[i]),
        Source::Sunk(j) => {
            let object = objects[usize::from(j)];
            emit(opt, buf, IrOp::BOX, IrType::VAL, object.0, 0)
        }
        Source::Raw(_) => Ok(IrRef::NONE_OPERAND),
    }
}

impl Plan {
    /// One past the highest inherit slot (relative to the loop BASE).
    pub fn extent(&self) -> u32 {
        self.loads.last().map_or(0, |load| load.entry.slot + 1)
    }

    /// The slot entries (relative to the loop BASE) holding a sunk object, with the object.
    pub fn slots(&self) -> &[(u32, u16)] {
        &self.slots
    }

    /// The code constants of the replayed closures, which the recording roots before
    /// [`Self::build`] names them.
    pub fn codes(&self) -> impl Iterator<Item = Value> + '_ {
        self.objects.iter().filter_map(|object| match object.shape {
            Shape::Function { code, .. } => Some(code),
            _ => None,
        })
    }

    /// Unchecked loads of the side head's scratch slots, before anything can collect.
    /// A later virtual frame can reuse their indices for unrelated bindings.
    ///
    /// # Errors
    /// The buffer is full.
    pub fn load(&self, opt: &mut Opt, buf: &mut IrBuf) -> Result<Vec<IrRef>, IrError> {
        self.loads
            .iter()
            .map(|load| {
                let slot = u16::try_from(load.entry.slot).unwrap_or(u16::MAX);
                emit(opt, buf, IrOp::SLOAD, load.ty, slot, SLOAD_PARENT | SLOAD_INHERIT)
            })
            .collect()
    }

    /// Allocates the objects from `loaded` (the refs [`Self::load`] returned), each followed
    /// by its stores; their refs by object.
    ///
    /// # Errors
    /// The buffer is full.
    pub fn build(
        &self,
        opt: &mut Opt,
        buf: &mut IrBuf,
        loaded: &[IrRef],
    ) -> Result<Vec<IrRef>, IrError> {
        let mut refs = vec![IrRef::NONE_OPERAND; self.objects.len()];
        for &k in &self.order {
            let k = usize::from(k);
            let object = &self.objects[k];
            let source = |source: Source, refs: &[IrRef]| match source {
                Source::Load(i) => loaded[i],
                Source::Sunk(j) => refs[usize::from(j)],
                Source::Raw(_) => IrRef::NONE_OPERAND,
            };
            let alloc = match object.shape {
                Shape::Tuple(n) => emit(opt, buf, IrOp::NEWTUPLE, IrType::TUPLE.guarded(), n, 0)?,
                Shape::List(n) => emit(opt, buf, IrOp::NEWLIST, IrType::LIST.guarded(), n, 0)?,
                Shape::Iter { tuple, sequence } => {
                    let sequence = source(sequence, &refs);
                    let t = IrType::OBJ.guarded();
                    let kind = u16::from(tuple);
                    emit(opt, buf, IrOp::NEWITER, t, sequence.0, kind)?
                }
                // The recorder's chain (`record::access::make_function`).
                Shape::Function { code, spec, args } => {
                    let mut chain = match IrType::of_heap_kind(code.kind()) {
                        Some(t) => buf.kobj(t, code.to_bits() & Value::PAYLOAD_MASK)?,
                        None => buf.kval(code.to_bits())?,
                    };
                    let spec = buf.ki64(spec)?;
                    for arg in [spec, source(args[0], &refs), source(args[1], &refs), source(args[2], &refs)] {
                        chain = emit(opt, buf, IrOp::CARG, IrType::NIL, chain.0, arg.0)?;
                    }
                    emit(opt, buf, IrOp::NEWFUNC, IrType::FUNC.guarded(), chain.0, 0)?
                }
            };
            refs[k] = alloc;
            let list = matches!(object.shape, Shape::List(_));
            for write in &object.writes {
                match *write {
                    Write::Item(index, source) => {
                        let value = value_of(opt, buf, source, loaded, &refs)?;
                        let base = items(opt, buf, list, alloc)?;
                        let index = buf.ki64(index)?;
                        let at = emit(opt, buf, IrOp::AREF, IrType::PTR, base.0, index.0)?;
                        emit(opt, buf, IrOp::ASTORE, IrType::NIL, at.0, value.0)?;
                    }
                    Write::Field(field, source) => {
                        let t = field.kind().ir_type();
                        let value = match source {
                            Source::Raw(bits) => raw_constant(buf, t, bits)?,
                            _ => value_of(opt, buf, source, loaded, &refs)?,
                        };
                        let at = emit(opt, buf, IrOp::FREF, IrType::PTR, alloc.0, field as u16)?;
                        emit(opt, buf, IrOp::FSTORE, IrType::NIL, at.0, value.0)?;
                    }
                }
            }
        }
        Ok(refs)
    }

    /// Snapshot 0's deferred image stores of the first copy `objects` (front entries, `SINK`).
    pub fn pending(&self, loaded: &[IrRef], objects: &[IrRef]) -> Vec<SnapEntry> {
        self.images
            .iter()
            .map(|image| {
                SnapEntry::store(
                    loaded[image.generator],
                    StoreTarget::Image(image.slot),
                    objects[usize::from(image.value)],
                )
                .with_flags(SnapEntry::SINK)
            })
            .collect()
    }

    /// The parent's delayed image stores of the second copy `objects`, made for real (each
    /// with the generator's write barrier).
    ///
    /// # Errors
    /// The buffer is full.
    pub fn store(
        &self,
        opt: &mut Opt,
        buf: &mut IrBuf,
        loaded: &[IrRef],
        objects: &[IrRef],
    ) -> Result<(), IrError> {
        for image in &self.images {
            let generator = loaded[image.generator];
            let value = value_of(opt, buf, Source::Sunk(image.value), loaded, objects)?;
            let field = Field::GenImage as u16;
            let base = emit(opt, buf, IrOp::FREF, IrType::PTR, generator.0, field)?;
            let index = buf.ki64(i64::from(image.slot))?;
            let at = emit(opt, buf, IrOp::AREF, IrType::PTR, base.0, index.0)?;
            emit(opt, buf, IrOp::ASTORE, IrType::NIL, at.0, value.0)?;
            emit(opt, buf, IrOp::OBAR, IrType::NIL, generator.0, 0)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
