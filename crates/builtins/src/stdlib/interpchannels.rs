//! The native `_interpchannels` module: cross-interpreter channels (CPython 3.15's
//! `Modules/_interpchannelsmodule.c`; docs/design/subinterpreters.md §6.6).
//!
//! Channels are process-global: one registry behind a mutex maps channel ids (0, 1, …, never
//! reused) to channels, each with a queue of interpreter-neutral items ([`XiData`] wire values),
//! the interpreters associated with its send and receive ends, its defaults and its open /
//! closing state. A channel lives while `ChannelID` objects refer to it (their finalizers release
//! it). A blocking send waits, with the caller's GIL released, until a receiver took its item.
//! The Python layer (`GLUE`) holds argument checks, the exception classes, `ChannelID` and the
//! encoding of objects, shared with `_interpreters`.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use abi::Value;
use objects::structseq::{self, StructSeqField, StructSeqSpec};
use objects::tuple;
use objects::{Exc, MethodDef, NativeFn, PyResult, Rt, int, list};
use vm::interpreters as registry;
use vm::{TypeKey, VmThread};

use super::interpreters::{self, XiData};

/// `ERR_CHANNEL_NOT_FOUND`.
const NOT_FOUND: i64 = -2;
/// `ERR_CHANNEL_CLOSED`.
const CLOSED: i64 = -3;
/// `ERR_CHANNEL_INTERP_CLOSED`.
const INTERP_CLOSED: i64 = -4;
/// `ERR_CHANNEL_EMPTY`.
const EMPTY: i64 = -5;
/// `ERR_CHANNEL_NOT_EMPTY`.
const NOT_EMPTY: i64 = -6;
/// `ERR_CHANNEL_CLOSED_WAITING`.
const CLOSED_WAITING: i64 = -10;
/// `UNBOUND_REMOVE`.
const UNBOUND_REMOVE: i64 = 1;
/// How long a blocking send waits before it services signals again.
const WAIT_SLICE: Duration = Duration::from_millis(20);

/// Registry identity of `_interpchannels.ChannelInfo`.
static CHANNEL_INFO: TypeKey = TypeKey::new("_interpchannels.ChannelInfo");

/// What a blocking sender waits for: its item was taken (`received`) or dropped.
#[derive(Default)]
struct Waiting {
    /// `(released, received)`.
    state: Mutex<(bool, bool)>,
    /// Signalled on release.
    released: Condvar,
}

impl Waiting {
    /// Releases the sender: its item was received or dropped.
    fn release(&self, received: bool) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.0 {
            *state = (true, received);
            self.released.notify_all();
        }
    }

    /// `(released, received)` after waiting up to `slice`.
    fn wait(&self, slice: Duration) -> (bool, bool) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.0 {
            return *state;
        }
        let (state, _) = self
            .released
            .wait_timeout(state, slice)
            .unwrap_or_else(PoisonError::into_inner);
        *state
    }
}

/// One queued object.
struct Item {
    /// A number no other item had.
    id: u64,
    /// The interpreter that sent it.
    interpreter: i64,
    /// Its data; `None` once its interpreter was destroyed.
    data: Option<XiData>,
    /// Its blocking sender.
    waiting: Option<Arc<Waiting>>,
    /// What a `recv` returns once the data is gone.
    unboundop: i64,
}

impl Drop for Item {
    fn drop(&mut self) {
        if let Some(waiting) = &self.waiting {
            waiting.release(false);
        }
    }
}

/// One interpreter's association with an end of a channel.
struct End {
    /// The interpreter.
    interpreter: i64,
    /// Not released.
    open: bool,
}

/// One channel.
struct Channel {
    /// Queued items, oldest first.
    queue: VecDeque<Item>,
    /// Interpreters associated with the send end, in association order.
    send: Vec<End>,
    /// Interpreters associated with the receive end, in association order.
    recv: Vec<End>,
    /// The default unbound op of `send`.
    unboundop: i64,
    /// The default fallback of `send`.
    fallback: i64,
    /// Not closed.
    open: bool,
    /// Closed for sending while items remain; fully closed once empty.
    closing: bool,
}

impl Channel {
    /// The open ends of both sides.
    fn open_counts(&self) -> (usize, usize) {
        (
            self.send.iter().filter(|end| end.open).count(),
            self.recv.iter().filter(|end| end.open).count(),
        )
    }

    /// CPython's `_channelends_is_open`.
    fn ends_open(&self) -> bool {
        let (send, recv) = self.open_counts();
        send != 0 || recv != 0 || (self.send.is_empty() && self.recv.is_empty())
    }

    /// Associates `interpreter` with one end; `INTERP_CLOSED` if it released that end.
    fn associate(&mut self, interpreter: i64, send: bool) -> i64 {
        let ends = if send { &mut self.send } else { &mut self.recv };
        match ends.iter().find(|end| end.interpreter == interpreter) {
            Some(end) if !end.open => INTERP_CLOSED,
            Some(_) => 0,
            None => {
                ends.push(End {
                    interpreter,
                    open: true,
                });
                0
            }
        }
    }

    /// Releases `interpreter`'s association with one end, adding it first if it had none.
    fn release_end(&mut self, interpreter: i64, send: bool) {
        let ends = if send { &mut self.send } else { &mut self.recv };
        match ends.iter_mut().find(|end| end.interpreter == interpreter) {
            Some(end) => end.open = false,
            None => ends.push(End {
                interpreter,
                open: false,
            }),
        }
    }
}

/// One channel id: the channel until it closes, and the `ChannelID` objects referring to it.
struct Ref {
    /// The id.
    cid: i64,
    /// The channel; `None` once closed.
    channel: Option<Channel>,
    /// Live `ChannelID` objects.
    objects: i64,
}

/// Every channel of the process.
struct Channels {
    /// The id the next channel gets.
    next_id: i64,
    /// The number the next item gets.
    next_item: u64,
    /// Channel ids, newest first.
    refs: Vec<Ref>,
    /// Items received whose senders wait to hear how decoding went.
    receiving: Vec<(u64, Arc<Waiting>)>,
}

/// The registry.
static CHANNELS: Mutex<Channels> = Mutex::new(Channels {
    next_id: 0,
    next_item: 1,
    refs: Vec::new(),
    receiving: Vec::new(),
});

/// The registry, also after a thread panicked while holding it.
fn channels() -> MutexGuard<'static, Channels> {
    CHANNELS.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Channels {
    /// The ref of `cid`.
    fn find(&mut self, cid: i64) -> Option<&mut Ref> {
        self.refs.iter_mut().find(|entry| entry.cid == cid)
    }

    /// The open channel `cid` (CPython's `_channels_lookup`), or the error code.
    fn lookup(&mut self, cid: i64) -> Result<&mut Channel, i64> {
        let entry = self.find(cid).ok_or(NOT_FOUND)?;
        match entry.channel.as_mut() {
            Some(channel) if channel.open => Ok(channel),
            _ => Err(CLOSED),
        }
    }

    /// Fully closes `cid` once its last item left a closing channel.
    fn finish_closing(&mut self, cid: i64) {
        if let Some(entry) = self.find(cid)
            && entry
                .channel
                .as_ref()
                .is_some_and(|channel| channel.closing && channel.queue.is_empty())
        {
            entry.channel = None;
        }
    }
}

/// An int argument the Python layer validated.
fn int_arg(rt: &mut Rt, value: Value) -> PyResult<i64> {
    int::to_i64(value).ok_or_else(|| rt.raise(Exc::OverflowError, "int too big to convert"))
}

/// A small int as a value.
const fn small(value: i64) -> Value {
    Value::int(value).expect("small int")
}

/// A bool as a value.
const fn flag(on: bool) -> Value {
    if on { Value::TRUE } else { Value::FALSE }
}

/// The running interpreter's id.
fn interpreter_id(rt: &mut Rt) -> i64 {
    // SAFETY: native module functions receive the `Rt` prefix of their `VmThread`.
    registry::id_of(unsafe { VmThread::from_rt(rt) })
}

/// `_c_create(unboundop, fallback)`: the new channel's id.
fn c_create(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let unboundop = int_arg(rt, args[0])?;
    let fallback = int_arg(rt, args[1])?;
    let mut registry = channels();
    let cid = registry.next_id;
    registry.next_id += 1;
    registry.refs.insert(
        0,
        Ref {
            cid,
            channel: Some(Channel {
                queue: VecDeque::new(),
                send: Vec::new(),
                recv: Vec::new(),
                unboundop,
                fallback,
                open: true,
                closing: false,
            }),
            objects: 0,
        },
    );
    Ok(small(cid))
}

/// `_c_destroy(cid)`: 0 or `NOT_FOUND`.
fn c_destroy(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let cid = int_arg(rt, args[0])?;
    let removed = {
        let mut registry = channels();
        let index = registry.refs.iter().position(|entry| entry.cid == cid);
        index.map(|index| registry.refs.remove(index))
    };
    Ok(small(if removed.is_some() { 0 } else { NOT_FOUND }))
}

/// `_c_list()`: `[(cid, unboundop, fallback), ...]` of the open channels, newest first.
fn c_list(rt: &mut Rt, _module: Value, _args: &[Value]) -> PyResult<Value> {
    let rows: Vec<(i64, i64, i64)> = channels()
        .refs
        .iter()
        .filter_map(|entry| {
            let channel = entry.channel.as_ref()?;
            Some((entry.cid, channel.unboundop, channel.fallback))
        })
        .collect();
    let result = list::from_slice(rt, &[])?;
    let items = objects::Gc::<list::List>::downcast(result).expect("a fresh list");
    for (cid, unboundop, fallback) in rows {
        let row = tuple::from_slice(rt, &[small(cid), small(unboundop), small(fallback)])?;
        list::append(rt, items, row)?;
    }
    Ok(result)
}

/// `_c_add_id(cid)`: a `ChannelID` object now refers to `cid`; 0 or `NOT_FOUND`.
fn c_add_id(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let cid = int_arg(rt, args[0])?;
    let mut registry = channels();
    Ok(small(match registry.find(cid) {
        Some(entry) => {
            entry.objects += 1;
            0
        }
        None => NOT_FOUND,
    }))
}

/// `_c_release_id(cid)`: a `ChannelID` object died; the last one destroys the channel.
fn c_release_id(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let cid = int_arg(rt, args[0])?;
    let removed = {
        let mut registry = channels();
        match registry.refs.iter().position(|entry| entry.cid == cid) {
            Some(index) => {
                registry.refs[index].objects -= 1;
                (registry.refs[index].objects == 0).then(|| registry.refs.remove(index))
            }
            None => None,
        }
    };
    drop(removed);
    Ok(Value::NONE)
}

/// `_c_lookup(cid, sending)`: `(unboundop, fallback)` of the open channel, or an error code
/// (`CLOSED` too for a closing channel when `sending`).
fn c_lookup(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let cid = int_arg(rt, args[0])?;
    let sending = args[1] == Value::TRUE;
    let found = channels()
        .lookup(cid)
        .map(|channel| (channel.unboundop, channel.fallback, channel.closing));
    match found {
        Err(code) => Ok(small(code)),
        Ok((_, _, true)) if sending => Ok(small(CLOSED)),
        Ok((unboundop, fallback, _)) => tuple::from_slice(rt, &[small(unboundop), small(fallback)]),
    }
}

/// Adds an item to channel `cid` (CPython's `_channel_add`): its number, or the error code.
fn add(
    cid: i64,
    interpreter: i64,
    data: XiData,
    unboundop: i64,
    waiting: Option<Arc<Waiting>>,
) -> Result<u64, i64> {
    let mut registry = channels();
    let id = registry.next_item;
    registry.next_item += 1;
    let channel = registry.lookup(cid)?;
    if channel.closing {
        return Err(CLOSED);
    }
    if channel.associate(interpreter, true) != 0 {
        return Err(INTERP_CLOSED);
    }
    channel.queue.push_back(Item {
        id,
        interpreter,
        data: Some(data),
        waiting,
        unboundop,
    });
    Ok(id)
}

/// Removes item `id` from channel `cid` if it is still queued (CPython's
/// `channel_clear_sent`).
fn unsend(cid: i64, id: u64) {
    let removed = {
        let mut registry = channels();
        let Ok(channel) = registry.lookup(cid) else {
            return;
        };
        let index = channel.queue.iter().position(|item| item.id == id);
        let removed = index.and_then(|index| channel.queue.remove(index));
        registry.finish_closing(cid);
        removed
    };
    drop(removed);
}

/// `_c_send(cid, item, unboundop, timeout_ns)`: queues the wire item; with `timeout_ns` not
/// `None` (−1: forever) waits until it is received. 0, an error code (`CLOSED_WAITING` when
/// the channel dropped it), or `TimeoutError`.
fn c_send(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let cid = int_arg(rt, args[0])?;
    let Some(data) = XiData::from_value(rt, args[1])? else {
        return Err(rt.raise(Exc::TypeError, "item is not a wire value"));
    };
    let unboundop = int_arg(rt, args[2])?;
    let timeout = if args[3].is_none() {
        None
    } else {
        Some(int_arg(rt, args[3])?)
    };
    let interpreter = interpreter_id(rt);
    let Some(timeout) = timeout else {
        let added = add(cid, interpreter, data, unboundop, None);
        return Ok(small(added.err().unwrap_or(0)));
    };
    let waiting = Arc::new(Waiting::default());
    // SAFETY: native module functions receive the `Rt` prefix of their `VmThread`.
    let vm = unsafe { VmThread::from_rt(rt) };
    vm.service_poll()?;
    let id = match add(
        cid,
        interpreter,
        data,
        unboundop,
        Some(Arc::clone(&waiting)),
    ) {
        Ok(id) => id,
        Err(code) => return Ok(small(code)),
    };
    let deadline = u64::try_from(timeout)
        .ok()
        .map(|nanos| Instant::now() + Duration::from_nanos(nanos));
    loop {
        let slice = deadline.map_or(WAIT_SLICE, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .min(WAIT_SLICE)
        });
        let shared = Arc::clone(&waiting);
        let (released, received) = vm.allow_threads(move || shared.wait(slice));
        if released {
            return Ok(small(if received { 0 } else { CLOSED_WAITING }));
        }
        if let Err(raised) = vm.service_poll() {
            unsend(cid, id);
            let (_, received) = waiting.wait(Duration::ZERO);
            if received {
                vm.rt.clear_exception();
                return Ok(small(0));
            }
            return Err(raised);
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            unsend(cid, id);
            let (_, received) = waiting.wait(Duration::ZERO);
            if received {
                return Ok(small(0));
            }
            return Err(vm.rt.raise(Exc::TimeoutError, "timed out"));
        }
    }
}

/// `_c_recv(cid)`: `(item, unboundop, token)` for the next item (`item` `None` when its
/// interpreter is gone; `token` names its blocking sender for [`c_received`]), or an error code.
fn c_recv(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let cid = int_arg(rt, args[0])?;
    let interpreter = interpreter_id(rt);
    let popped = {
        let mut registry = channels();
        let channel = match registry.lookup(cid) {
            Ok(channel) => channel,
            Err(code) => return Ok(small(code)),
        };
        if channel.associate(interpreter, false) != 0 {
            return Ok(small(INTERP_CLOSED));
        }
        let Some(mut item) = channel.queue.pop_front() else {
            if channel.closing {
                channel.open = false;
            }
            registry.finish_closing(cid);
            return Ok(small(EMPTY));
        };
        let waiting = item.waiting.take();
        let token = waiting.map(|waiting| {
            registry.receiving.push((item.id, waiting));
            item.id
        });
        registry.finish_closing(cid);
        (item.data.take(), item.unboundop, token)
    };
    let (data, unboundop, token) = popped;
    let token = token.map_or(Value::NONE, |token| {
        small(i64::try_from(token).expect("item numbers stay small"))
    });
    match data {
        Some(data) => {
            let value = data.to_value(rt)?;
            tuple::from_slice(rt, &[value, Value::NONE, token])
        }
        None => tuple::from_slice(rt, &[Value::NONE, small(unboundop), token]),
    }
}

/// `_c_received(token, ok)`: tells the blocking sender of a received item whether it was
/// decoded.
fn c_received(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let token = int_arg(rt, args[0])?;
    let received = args[1] == Value::TRUE;
    let waiting = {
        let mut registry = channels();
        let index = registry
            .receiving
            .iter()
            .position(|(id, _)| i64::try_from(*id).is_ok_and(|id| id == token));
        index.map(|index| registry.receiving.swap_remove(index).1)
    };
    if let Some(waiting) = waiting {
        waiting.release(received);
    }
    Ok(Value::NONE)
}

/// `_c_release(cid, send, recv)`: releases the running interpreter's association with the
/// given ends (CPython's `channel_release`); 0 or an error code.
fn c_release(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let cid = int_arg(rt, args[0])?;
    let send = args[1] == Value::TRUE;
    let recv = args[2] == Value::TRUE;
    let interpreter = interpreter_id(rt);
    let mut registry = channels();
    let channel = match registry.lookup(cid) {
        Ok(channel) => channel,
        Err(code) => return Ok(small(code)),
    };
    if send {
        channel.release_end(interpreter, true);
    }
    if recv {
        channel.release_end(interpreter, false);
    }
    channel.open = channel.ends_open();
    Ok(small(0))
}

/// `_c_close(cid, end, force)`: CPython's `_channels_close` (`end` 1 send, −1 recv, 0 both);
/// 0 or an error code.
fn c_close(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let cid = int_arg(rt, args[0])?;
    let end = int_arg(rt, args[1])?;
    let force = args[2] == Value::TRUE;
    let dropped = {
        let mut registry = channels();
        let Some(entry) = registry.find(cid) else {
            return Ok(small(NOT_FOUND));
        };
        let Some(channel) = entry.channel.as_mut() else {
            return Ok(small(CLOSED));
        };
        if !force && end == 1 && channel.closing {
            return Ok(small(CLOSED));
        }
        if !channel.open {
            return Ok(small(CLOSED));
        }
        if !force && !channel.queue.is_empty() {
            if end != 1 {
                return Ok(small(NOT_EMPTY));
            }
            channel.closing = true;
            return Ok(small(0));
        }
        channel.open = false;
        entry.channel.take()
    };
    drop(dropped);
    Ok(small(0))
}

/// `_c_count(cid)`: the queued items, or an error code.
fn c_count(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let cid = int_arg(rt, args[0])?;
    let count = channels().lookup(cid).map(|channel| channel.queue.len());
    match count {
        Ok(count) => int::from_i64(rt, i64::try_from(count).unwrap_or(i64::MAX)),
        Err(code) => Ok(small(code)),
    }
}

/// `_c_associated(cid, interpreter, send)`: whether `interpreter` is associated with (and has
/// not released) the end, or an error code.
fn c_associated(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let cid = int_arg(rt, args[0])?;
    let interpreter = int_arg(rt, args[1])?;
    let send = args[2] == Value::TRUE;
    let mut registry = channels();
    let channel = match registry.lookup(cid) {
        Ok(channel) => channel,
        Err(code) => return Ok(small(code)),
    };
    if send && channel.closing {
        return Ok(small(CLOSED));
    }
    let ends = if send { &channel.send } else { &channel.recv };
    Ok(flag(
        ends.iter()
            .any(|end| end.interpreter == interpreter && end.open),
    ))
}

/// `_c_info(cid)`: a `ChannelInfo` for the running interpreter, or an error code.
fn c_info(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let cid = int_arg(rt, args[0])?;
    let interpreter = interpreter_id(rt);
    let info = {
        let mut registry = channels();
        let Some(entry) = registry.find(cid) else {
            return Ok(small(NOT_FOUND));
        };
        info_of(entry.channel.as_ref(), interpreter)
    };
    let mut values = [Value::NONE; 16];
    for (slot, &number) in values.iter_mut().zip(info.iter()) {
        *slot = int::from_i64(rt, number)?;
    }
    for index in [0, 1, 2, 12, 13, 14, 15] {
        values[index] = flag(info[index] != 0);
    }
    // SAFETY: native module functions receive the `Rt` prefix of their `VmThread`.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm.registered_type(&CHANNEL_INFO).ok_or_else(|| {
        vm.rt
            .raise(Exc::RuntimeError, "ChannelInfo is not registered")
    })?;
    structseq::new(&mut vm.rt, ty, &values)
}

/// The 16 fields of CPython's `channel_info` for `channel` (`None`: closed), seen from
/// `interpreter`.
fn info_of(channel: Option<&Channel>, interpreter: i64) -> [i64; 16] {
    let mut info = [0; 16];
    let Some(channel) = channel.filter(|channel| channel.open) else {
        info[2] = 1;
        return info;
    };
    let closing = channel.closing;
    info[0] = i64::from(!closing);
    info[1] = i64::from(closing);
    info[3] = i64::try_from(channel.queue.len()).unwrap_or(i64::MAX);
    let (mut send_only, mut send_only_released) = (0, 0);
    let (mut recv_only, mut recv_only_released) = (0, 0);
    let (mut both, mut both_released, mut both_send_released, mut both_recv_released) =
        (0, 0, 0, 0);
    let (mut cur_send, mut cur_recv) = (0, 0);
    for end in &channel.send {
        if end.interpreter == interpreter {
            cur_send = if end.open { 1 } else { -1 };
        }
        if end.open {
            send_only += 1;
        } else {
            send_only_released += 1;
        }
    }
    for end in &channel.recv {
        if end.interpreter == interpreter {
            cur_recv = if end.open { 1 } else { -1 };
        }
        match channel
            .send
            .iter()
            .find(|send| send.interpreter == end.interpreter)
        {
            None if end.open => recv_only += 1,
            None => recv_only_released += 1,
            Some(send) => match (end.open, send.open) {
                (true, true) => {
                    both += 1;
                    send_only -= 1;
                }
                (true, false) => {
                    both_recv_released += 1;
                    send_only_released -= 1;
                }
                (false, true) => {
                    both_send_released += 1;
                    send_only -= 1;
                }
                (false, false) => {
                    both_released += 1;
                    send_only_released -= 1;
                }
            },
        }
    }
    info[4] = send_only;
    info[5] = send_only_released;
    info[6] = recv_only;
    info[7] = recv_only_released;
    info[8] = both;
    info[9] = both_released;
    info[10] = both_send_released;
    info[11] = both_recv_released;
    info[12] = i64::from(cur_send == 1);
    info[13] = i64::from(cur_send == -1);
    info[14] = i64::from(cur_recv == 1);
    info[15] = i64::from(cur_recv == -1);
    info
}

/// Applies the unbound ops of the items interpreter `vm` sent and releases its ends: it is
/// being destroyed (CPython's `_channels_clear_interpreter`).
fn clear_interpreter(vm: &mut VmThread) {
    let interpreter = registry::id_of(vm);
    let mut dropped = Vec::new();
    {
        let mut registry = channels();
        for entry in &mut registry.refs {
            let Some(channel) = entry.channel.as_mut() else {
                continue;
            };
            let mut kept = VecDeque::with_capacity(channel.queue.len());
            for mut item in channel.queue.drain(..) {
                if item.interpreter == interpreter && item.data.is_some() {
                    if item.unboundop == UNBOUND_REMOVE {
                        dropped.push(item);
                        continue;
                    }
                    item.data = None;
                }
                kept.push_back(item);
            }
            channel.queue = kept;
            for end in channel.send.iter_mut().chain(channel.recv.iter_mut()) {
                if end.interpreter == interpreter {
                    end.open = false;
                }
            }
            channel.open = channel.ends_open();
        }
    }
    drop(dropped);
}

/// Defines a positional native for the glue namespace.
const fn primitive(
    name: &'static str,
    count: u16,
    f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>,
) -> MethodDef {
    MethodDef::method(
        name,
        NativeFn::Positional {
            min: count,
            max: count,
            f,
        },
    )
}

/// The Rust primitives the glue calls.
static PRIMITIVES: &[MethodDef] = &[
    primitive("_c_create", 2, c_create),
    primitive("_c_destroy", 1, c_destroy),
    primitive("_c_list", 0, c_list),
    primitive("_c_add_id", 1, c_add_id),
    primitive("_c_release_id", 1, c_release_id),
    primitive("_c_lookup", 2, c_lookup),
    primitive("_c_send", 4, c_send),
    primitive("_c_recv", 1, c_recv),
    primitive("_c_received", 2, c_received),
    primitive("_c_release", 3, c_release),
    primitive("_c_close", 3, c_close),
    primitive("_c_count", 1, c_count),
    primitive("_c_associated", 3, c_associated),
    primitive("_c_info", 1, c_info),
];

/// The names the module exports from the glue namespace.
const PUBLIC: &[&str] = &[
    "ChannelClosedError",
    "ChannelEmptyError",
    "ChannelError",
    "ChannelID",
    "ChannelInfo",
    "ChannelNotEmptyError",
    "ChannelNotFoundError",
    "_channel_id",
    "_register_end_types",
    "close",
    "create",
    "destroy",
    "get_channel_defaults",
    "get_count",
    "get_info",
    "list_all",
    "list_interpreters",
    "recv",
    "release",
    "send",
    "send_buffer",
];

/// `ChannelInfo`'s fields (CPython's `channel_info_fields`).
const INFO_FIELDS: &[StructSeqField<'static>] = &[
    StructSeqField::named("open", Some("both ends are open")),
    StructSeqField::named("closing", Some("send is closed, recv is non-empty")),
    StructSeqField::named("closed", Some("both ends are closed")),
    StructSeqField::named("count", Some("queued objects")),
    StructSeqField::named(
        "num_interp_send",
        Some("interpreters bound to the send end"),
    ),
    StructSeqField::named(
        "num_interp_send_released",
        Some("interpreters bound to the send end and released"),
    ),
    StructSeqField::named(
        "num_interp_recv",
        Some("interpreters bound to the send end"),
    ),
    StructSeqField::named(
        "num_interp_recv_released",
        Some("interpreters bound to the send end and released"),
    ),
    StructSeqField::named("num_interp_both", Some("interpreters bound to both ends")),
    StructSeqField::named(
        "num_interp_both_released",
        Some("interpreters bound to both ends and released_from_both"),
    ),
    StructSeqField::named(
        "num_interp_both_send_released",
        Some("interpreters bound to both ends and released_from_the send end"),
    ),
    StructSeqField::named(
        "num_interp_both_recv_released",
        Some("interpreters bound to both ends and released_from_the recv end"),
    ),
    StructSeqField::named(
        "send_associated",
        Some("current interpreter is bound to the send end"),
    ),
    StructSeqField::named(
        "send_released",
        Some("current interpreter *was* bound to the send end"),
    ),
    StructSeqField::named(
        "recv_associated",
        Some("current interpreter is bound to the recv end"),
    ),
    StructSeqField::named(
        "recv_released",
        Some("current interpreter *was* bound to the recv end"),
    ),
];

/// Creates `_interpchannels`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let shared = interpreters::glue(vm)?.value(&vm.rt);
    let info = if let Some(ty) = vm.registered_type(&CHANNEL_INFO) {
        ty
    } else {
        let ty = structseq::new_type(
            &mut vm.rt,
            &StructSeqSpec {
                name: "ChannelInfo",
                module: "_interpchannels",
                doc: Some("ChannelInfo\n\nA named tuple of a channel's state."),
                fields: INFO_FIELDS,
                n_in_sequence: 8,
                constructible: true,
            },
        )?;
        vm.register_type(&CHANNEL_INFO, ty);
        ty
    };
    let info = info.value(&vm.rt);
    let module = crate::module::new(vm, "_interpchannels")?;
    let doc = objects::string::from_str(
        &mut vm.rt,
        "This module provides primitive operations to manage Python interpreters.\nThe 'interpreters' module provides a more convenient interface.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    let namespace = interpreters::run_glue(
        vm,
        module,
        &interpreters::CHANNELS_GLUE,
        PRIMITIVES,
        &[("_xi", shared), ("ChannelInfo", info)],
    )?;
    interpreters::export(vm, module, namespace, PUBLIC)?;
    vm.at_teardown(clear_interpreter);
    Ok(module)
}
