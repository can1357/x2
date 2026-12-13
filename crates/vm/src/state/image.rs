//! The interpreter's own tables in a heap image (ADR 0213): module, type and state tables,
//! the hooks the installers registered, and the native-module registry. Values in tables
//! indexed by a registry key slot are recorded under their key (the `static` holding the
//! slot), so a process that numbered its slots differently places them right.
//!
//! [`Interpreter::image_save`] names every field in an exhaustive pattern: a field added to
//! [`Interpreter`] does not compile until it is given a place here.

use core::ops::Range;

use abi::Value;
use gc::{ImageReader, ImageRefusal, ImageWriter, Relocation};
use objects::image::{static_word, word_static};

use super::Interpreter;
use crate::native::{NativeInit, NativeModule, NativePhase};
use crate::registry::SlotSpace;

/// Version of the interpreter's table layout; bump on any change.
const TABLES_FORMAT: u32 = 2;

/// The error of a malformed or mismatched image.
fn malformed() -> String {
    "the heap image's interpreter tables are malformed".to_owned()
}

/// Writes a table of values indexed by key slots of `space` as `(key address, value)` pairs,
/// leaving out `absent` entries.
fn save_keyed(
    out: &mut ImageWriter,
    values: &[Value],
    absent: Value,
    space: SlotSpace,
    executable: &Range<usize>,
) -> Result<(), ImageRefusal> {
    let mut entries = Vec::new();
    for (slot, &value) in values.iter().enumerate() {
        if value == absent {
            continue;
        }
        let key = space
            .key_of(slot)
            .filter(|key| executable.contains(key))
            .ok_or_else(|| ImageRefusal::new("a registry key outside the executable", 0))?;
        entries.push((key, value));
    }
    out.usize(entries.len());
    for (key, value) in entries {
        out.usize(key);
        out.u64(value.to_bits());
    }
    Ok(())
}

/// Writes a `&'static str` as its address and length; refuses text outside the executable.
fn save_text(
    out: &mut ImageWriter,
    text: &'static str,
    executable: &Range<usize>,
) -> Result<(), ImageRefusal> {
    if !text.is_empty() && !executable.contains(&text.as_ptr().addr()) {
        return Err(ImageRefusal::new(
            format!("the name {text:?} outside the executable"),
            0,
        ));
    }
    out.u64(if text.is_empty() {
        0
    } else {
        text.as_ptr().addr() as u64
    });
    out.usize(text.len());
    Ok(())
}

/// Reads the image's words, moving values by the relocation and executable addresses by its
/// slide.
struct In<'a, 'b> {
    input: &'a mut ImageReader<'b>,
    relocation: &'a Relocation,
}

impl In<'_, '_> {
    fn u64(&mut self) -> Result<u64, String> {
        self.input.u64().ok_or_else(malformed)
    }

    fn usize(&mut self) -> Result<usize, String> {
        self.input.usize().ok_or_else(malformed)
    }

    fn value(&mut self) -> Result<Value, String> {
        let value = Value::from_bits(self.u64()?);
        self.relocation.value(value).ok_or_else(malformed)
    }

    /// # Safety
    /// The word was written by [`static_word`] for a `T` of this build.
    unsafe fn statik<T: Copy>(&mut self) -> Result<Option<T>, String> {
        let word = self.u64()?;
        // SAFETY: the caller's contract.
        Ok(unsafe { word_static::<T>(word, self.relocation.slide()) })
    }

    /// # Safety
    /// The words were written by [`save_text`] in a process running this build.
    unsafe fn text(&mut self) -> Result<&'static str, String> {
        let address = self.u64()?;
        let length = self.usize()?;
        if length == 0 {
            return Ok("");
        }
        let start = core::ptr::with_exposed_provenance::<u8>(
            (address as usize).wrapping_add(self.relocation.slide()),
        );
        // SAFETY: the caller's contract: a static UTF-8 text of this build, moved by the slide.
        Ok(unsafe { core::str::from_utf8_unchecked(core::slice::from_raw_parts(start, length)) })
    }

    /// A table [`save_keyed`] wrote, placed by this process's slots of `space`.
    ///
    /// # Safety
    /// The keys are static key slots of `space` of this build, recorded by [`save_keyed`].
    unsafe fn keyed(
        &mut self,
        space: SlotSpace,
        table: &mut Vec<Value>,
        absent: Value,
    ) -> Result<(), String> {
        let count = self.input.count(16).ok_or_else(malformed)?;
        for _ in 0..count {
            let key = self.relocation.static_address(self.usize()?);
            let value = self.value()?;
            // SAFETY: the caller's contract; the key moved with the executable.
            let slot = unsafe { space.slot_of(key) };
            if table.len() <= slot {
                table.resize(slot + 1, absent);
            }
            table[slot] = value;
        }
        Ok(())
    }

    /// # Safety
    /// As [`Self::statik`], for each function.
    unsafe fn functions<T: Copy>(&mut self) -> Result<Vec<T>, String> {
        let count = self.input.count(8).ok_or_else(malformed)?;
        (0..count)
            // SAFETY: the caller's contract.
            .map(|_| unsafe { self.statik::<T>() }?.ok_or_else(malformed))
            .collect()
    }
}

impl Interpreter {
    /// Writes the interpreter's tables for a heap image, after the runtime's (ADR 0213).
    /// `executable` is where the executable is mapped: every recorded key and name must lie
    /// inside.
    ///
    /// # Errors
    /// State an image cannot carry: audit callbacks, a JIT engine, a native module being
    /// initialised again, a private working directory or environment, a collection service
    /// in progress.
    pub(crate) fn image_save(
        &self,
        out: &mut ImageWriter,
        executable: &Range<usize>,
    ) -> Result<(), ImageRefusal> {
        let Self {
            rt: _,
            recursion_limit: _,
            pending_shared_poll: _,
            config: _,
            monitoring: _,
            hot: _,
            fail_materialise: _,
            jit,
            builtins,
            modules,
            sys_module,
            intrinsics,
            common,
            signal_hook,
            interrupt_hook,
            warning_hook,
            sourced_warning_hook,
            audit_hook,
            audit_callbacks,
            function_watch_hook,
            collection_hook,
            task_step_hooks,
            context_hooks,
            collection_baseline: _,
            collection_pending: _,
            servicing_queues,
            queued_collections: _,
            gc_frame,
            flush_hook,
            rooted_stdio,
            quiet_weak_callback,
            next_function_version,
            types,
            states,
            exit_hooks,
            teardown_hooks,
            finalizing,
            native_modules,
            js_internal_modules,
            library_ports,
            natives_initialized,
            native_reinit,
            superseded_types,
            name_cache: _,
            js_field: _,
            js_named: _,
            function_module: _,
            js_array_binding: _,
            js_native_next: _,
            js_native_self: _,
            js_array_species: _,
            js_front_chain: _,
            js_instance_targets: _,
            js_instance_answers: _,
            js_assign_layout: _,
            js_caught_types: _,
            js_error_classes: _,
            js_plain_args: _,
            js_promise,
            js_stack_limit: _,
            cache_stats: _,
            roots: _,
            gil: _,
            parking: _,
            thread_exit_hooks,
            module_locks: _,
            #[cfg(unix)]
            private_cwd,
            #[cfg(unix)]
            private_env,
            threads,
        } = self;
        let refuse = |reason: &str| Err(ImageRefusal::new(reason, 0));
        if *audit_callbacks {
            return refuse("audit hooks are installed");
        }
        if jit.is_some() {
            return refuse("a JIT engine is registered");
        }
        if *native_reinit != 0 || !superseded_types.is_empty() {
            return refuse("a native module is being initialised again");
        }
        if *finalizing || *servicing_queues || !gc_frame.is_null() {
            return refuse("the interpreter is finalizing or servicing collector queues");
        }
        #[cfg(unix)]
        if private_cwd.is_some() || private_env.is_some() {
            return refuse("the interpreter has a private working directory or environment");
        }
        out.u32(TABLES_FORMAT);
        for &value in [*builtins, *modules, *sys_module]
            .iter()
            .chain(intrinsics)
            .chain(common)
        {
            out.u64(value.to_bits());
        }
        for word in [
            static_word(*signal_hook),
            static_word(*interrupt_hook),
            static_word(*warning_hook),
            static_word(*sourced_warning_hook),
            static_word(*audit_hook),
            static_word(*function_watch_hook),
            static_word(*collection_hook),
            static_word(*flush_hook),
            static_word(*rooted_stdio),
            static_word(*quiet_weak_callback),
        ] {
            out.u64(word);
        }
        match task_step_hooks {
            Some(hooks) => {
                out.u8(1);
                out.u64(static_word(Some(hooks.probe)));
                out.u64(static_word(Some(hooks.enter)));
                out.u64(static_word(Some(hooks.finish)));
                out.u64(static_word(Some(hooks.abandon)));
            }
            None => out.u8(0),
        }
        match context_hooks {
            Some(hooks) => {
                out.u8(1);
                out.u64(static_word(Some(hooks.target)));
                out.u64(static_word(Some(hooks.enter)));
                out.u64(static_word(Some(hooks.exit)));
            }
            None => out.u8(0),
        }
        out.u32(*next_function_version);
        save_keyed(out, types, Value::NONE, SlotSpace::Types, executable)?;
        save_keyed(out, states, Value::UNBOUND, SlotSpace::States, executable)?;
        // SAFETY: the main thread's state is registered while the interpreter lives; the
        // capture runs on it with the GIL held.
        let thread_states = unsafe { &(*threads.main()).states };
        save_keyed(
            out,
            thread_states,
            Value::UNBOUND,
            SlotSpace::Threads,
            executable,
        )?;
        for hooks in [
            exit_hooks
                .iter()
                .map(|&hook| static_word(Some(hook)))
                .collect::<Vec<_>>(),
            teardown_hooks
                .iter()
                .map(|&hook| static_word(Some(hook)))
                .collect(),
            thread_exit_hooks
                .iter()
                .map(|&hook| static_word(Some(hook)))
                .collect(),
        ] {
            out.u64s(&hooks);
        }
        out.usize(native_modules.len());
        for (&name, module) in native_modules {
            save_text(out, name, executable)?;
            out.u64(static_word(Some(module.init)));
            out.u8(u8::from(module.phase == NativePhase::Multi));
        }
        out.usize(js_internal_modules.len());
        for (&name, &init) in js_internal_modules {
            save_text(out, name, executable)?;
            out.u64(static_word(Some(init)));
        }
        out.usize(library_ports.len());
        for (&name, &port) in library_ports {
            save_text(out, name, executable)?;
            out.u64(static_word(Some(port)));
        }
        out.usize(natives_initialized.len());
        for &name in natives_initialized {
            save_text(out, name, executable)?;
        }
        js_promise.image_save(out);
        Ok(())
    }

    /// Reads the tables [`Self::image_save`] wrote into an interpreter just assembled over the
    /// restored runtime, with nothing run on it yet.
    ///
    /// # Errors
    /// Malformed tables.
    pub(crate) fn image_load(
        &mut self,
        input: &mut ImageReader<'_>,
        relocation: &Relocation,
    ) -> Result<(), String> {
        let mut input = In { input, relocation };
        if input.input.u32() != Some(TABLES_FORMAT) {
            return Err(malformed());
        }
        self.builtins = input.value()?;
        self.modules = input.value()?;
        self.sys_module = input.value()?;
        for value in self.intrinsics.iter_mut().chain(self.common.iter_mut()) {
            *value = input.value()?;
        }
        // SAFETY: each word is this build's hook of the field's type, in `image_save`'s
        // order; the keys and names below are this build's statics.
        unsafe {
            self.signal_hook = input.statik()?;
            self.interrupt_hook = input.statik()?;
            self.warning_hook = input.statik()?;
            self.sourced_warning_hook = input.statik()?;
            self.audit_hook = input.statik()?;
            self.function_watch_hook = input.statik()?;
            self.collection_hook = input.statik()?;
            self.flush_hook = input.statik()?;
            self.rooted_stdio = input.statik()?;
            self.quiet_weak_callback = input.statik()?;
            self.task_step_hooks = match input.input.u8().ok_or_else(malformed)? {
                0 => None,
                1 => Some(crate::generator::TaskStepHooks {
                    probe: input.statik()?.ok_or_else(malformed)?,
                    enter: input.statik()?.ok_or_else(malformed)?,
                    finish: input.statik()?.ok_or_else(malformed)?,
                    abandon: input.statik()?.ok_or_else(malformed)?,
                }),
                _ => return Err(malformed()),
            };
            self.context_hooks = match input.input.u8().ok_or_else(malformed)? {
                0 => None,
                1 => Some(crate::frame::ContextHooks {
                    target: input.statik()?.ok_or_else(malformed)?,
                    enter: input.statik()?.ok_or_else(malformed)?,
                    exit: input.statik()?.ok_or_else(malformed)?,
                }),
                _ => return Err(malformed()),
            };
            self.next_function_version = input.input.u32().ok_or_else(malformed)?;
            input.keyed(SlotSpace::Types, &mut self.types, Value::NONE)?;
            input.keyed(SlotSpace::States, &mut self.states, Value::UNBOUND)?;
            let main = self.threads.main();
            input.keyed(SlotSpace::Threads, &mut (*main).states, Value::UNBOUND)?;
            self.exit_hooks = input.functions()?;
            self.teardown_hooks = input.functions()?;
            self.thread_exit_hooks = input.functions()?;
            let count = input.input.count(25).ok_or_else(malformed)?;
            for _ in 0..count {
                let name = input.text()?;
                let init = input.statik::<NativeInit>()?.ok_or_else(malformed)?;
                let phase = match input.input.u8().ok_or_else(malformed)? {
                    0 => NativePhase::Single,
                    1 => NativePhase::Multi,
                    _ => return Err(malformed()),
                };
                self.native_modules.insert(name, NativeModule { init, phase });
            }
            let count = input.input.count(24).ok_or_else(malformed)?;
            for _ in 0..count {
                let name = input.text()?;
                let init = input.statik()?.ok_or_else(malformed)?;
                self.js_internal_modules.insert(name, init);
            }
            let count = input.input.count(24).ok_or_else(malformed)?;
            for _ in 0..count {
                let name = input.text()?;
                let port = input.statik()?.ok_or_else(malformed)?;
                self.library_ports.insert(name, port);
            }
            let count = input.input.count(16).ok_or_else(malformed)?;
            for _ in 0..count {
                let name = input.text()?;
                self.natives_initialized.insert(name);
            }
        }
        self.js_promise
            .image_load(input.input, input.relocation)
            .ok_or_else(malformed)?;
        self.collection_baseline = self.rt.get_mut().heap().stats();
        Ok(())
    }

    /// The interpreter's roots in a fixed order, named, for the comparison of a restored
    /// interpreter with the one its image was captured from ([`objects::image::compare`]):
    /// those of its runtime, then its own tables, keyed tables by key.
    pub(crate) fn image_roots(&self, rt: &objects::Rt) -> Vec<(String, Value)> {
        let mut roots = rt.image_roots();
        roots.push(("builtins".to_owned(), self.builtins));
        roots.push(("sys.modules".to_owned(), self.modules));
        roots.push(("sys".to_owned(), self.sys_module));
        for (index, &value) in self.intrinsics.iter().enumerate() {
            roots.push((format!("intrinsic {index}"), value));
        }
        for (index, &value) in self.common.iter().enumerate() {
            roots.push((format!("common constant {index}"), value));
        }
        // SAFETY: the main thread's state is registered while the interpreter lives.
        let thread_states = unsafe { &(*self.threads.main()).states };
        for (space, values, absent) in [
            (SlotSpace::Types, &self.types, Value::NONE),
            (SlotSpace::States, &self.states, Value::UNBOUND),
            (SlotSpace::Threads, thread_states, Value::UNBOUND),
        ] {
            let mut keyed: Vec<(usize, Value)> = values
                .iter()
                .enumerate()
                .filter(|&(_, &value)| value != absent)
                .filter_map(|(slot, &value)| Some((space.key_of(slot)?, value)))
                .collect();
            keyed.sort_unstable_by_key(|&(key, _)| key);
            for (key, value) in keyed {
                roots.push((format!("{space:?} key at {key:#x}"), value));
            }
        }
        roots
    }
}
