//! POSIX spawn with native file actions and per-child process attributes.

use super::*;
use crate::stdlib::release;

/// Registry identity of Linux's native scheduler-parameter struct sequence.
#[cfg(target_os = "linux")]
pub static SCHED_PARAM: vm::TypeKey = vm::TypeKey::new("posix.sched_param");

#[cfg(target_os = "linux")]
static SCHED_FIELDS: &[objects::structseq::StructSeqField] =
    &[objects::structseq::StructSeqField::named(
        "sched_priority",
        Some("A scheduling parameter."),
    )];

#[cfg(target_os = "linux")]
static SCHED_NEW: MethodDef = MethodDef::new(NativeFn::Keywords(sched_param_new));

#[cfg(target_os = "linux")]
static SCHED_REDUCE: MethodDef =
    MethodDef::method("__reduce__", NativeFn::NoArgs(sched_param_reduce));

/// `sched_param.__reduce__`: `(type(self), (self.sched_priority,))`, as CPython's.
#[cfg(target_os = "linux")]
fn sched_param_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = rt.type_of(this).value(rt);
    let priority = objects::container::getitem(rt, this, Value::int(0).expect("zero"))?;
    let args = tuple::from_slice(rt, &[priority])?;
    tuple::from_slice(rt, &[class, args])
}

#[cfg(target_os = "linux")]
fn sched_param_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [priority] = bind(rt, "sched_param", args, names, ["sched_priority"], 1, 1)?;
    let class = Gc::<objects::Type>::downcast(class).expect("sched_param class");
    objects::structseq::new(rt, class, &[priority])
}

#[cfg(target_os = "linux")]
fn install_scheduler(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let class = if let Some(class) = vm.registered_type(&SCHED_PARAM) {
        class
    } else {
        let class = objects::structseq::new_type(
            &mut vm.rt,
            &objects::structseq::StructSeqSpec {
                name: "sched_param",
                module: "posix",
                doc: Some("A scheduling parameter."),
                fields: SCHED_FIELDS,
                n_in_sequence: 1,
                constructible: true,
            },
        )?;
        let constructor = objects::descr::from_method_def(&mut vm.rt, class, &SCHED_NEW)?;
        let key = intern::intern_static(&mut vm.rt, "__new__")?;
        let namespace = Gc::<dict::Dict>::downcast(class.dict.get()).expect("type namespace");
        dict::setitem(&mut vm.rt, namespace, key, constructor)?;
        let reduce = objects::descr::from_method_def(&mut vm.rt, class, &SCHED_REDUCE)?;
        let key = intern::intern_static(&mut vm.rt, "__reduce__")?;
        dict::setitem(&mut vm.rt, namespace, key, reduce)?;
        objects::slots::refresh(&vm.rt, class);
        vm.register_type(&SCHED_PARAM, class);
        class
    };
    let value = class.value(&vm.rt);
    crate::module::add(vm, module, "sched_param", value)
}

#[cfg(target_os = "linux")]
fn scheduler_flags(rt: &mut Rt, state: &mut SpawnState, scheduler: Value) -> PyResult<i32> {
    let scheduler = Gc::<tuple::Tuple>::downcast(scheduler).expect("validated scheduler tuple");
    if tuple::len(scheduler) != 2 {
        return Err(rt.raise(Exc::TypeError, "A scheduler tuple must have two elements"));
    }
    let policy = tuple::item(scheduler, 0);
    let parameter = tuple::item(scheduler, 1);
    // SAFETY: native POSIX functions receive their current VmThread runtime.
    let expected = unsafe { VmThread::from_rt(rt) }
        .registered_type(&SCHED_PARAM)
        .expect("scheduler parameter type installed");
    if rt.type_of(parameter) != expected {
        return Err(rt.raise(Exc::TypeError, "must have a sched_param object"));
    }
    let priority = objects::container::getitem(rt, parameter, Value::int(0).expect("zero"))?;
    let priority = fd(rt, priority)?;
    // SAFETY: Linux sched_param consists entirely of integer C fields, so zero is valid.
    let mut parameter = unsafe { core::mem::zeroed::<libc::sched_param>() };
    parameter.sched_priority = priority;
    let mut flags = libc::POSIX_SPAWN_SETSCHEDPARAM;
    if !policy.is_none() {
        let policy = fd(rt, policy)?;
        // SAFETY: state owns an initialized attributes object; policy is a scalar.
        let error =
            unsafe { libc::posix_spawnattr_setschedpolicy(&raw mut state.attributes, policy) };
        check(rt, error)?;
        flags |= libc::POSIX_SPAWN_SETSCHEDULER;
    }
    // SAFETY: attributes and the scheduler parameter structure are initialized.
    let error = unsafe {
        libc::posix_spawnattr_setschedparam(&raw mut state.attributes, &raw const parameter)
    };
    check(rt, error)?;
    Ok(flags)
}

/// Installs safe process creation without running interpreter code in a vfork child.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    #[cfg(target_os = "linux")]
    install_scheduler(vm, module)?;
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(())
}

pub(in crate::stdlib) struct SpawnState {
    pub(in crate::stdlib) attributes: libc::posix_spawnattr_t,
    pub(in crate::stdlib) actions: libc::posix_spawn_file_actions_t,
    paths: Vec<CString>,
}

impl SpawnState {
    pub(in crate::stdlib) fn new(rt: &mut Rt) -> PyResult<Self> {
        let mut attributes = core::mem::MaybeUninit::uninit();
        // SAFETY: attributes is aligned writable storage for one spawn attribute object.
        let error = unsafe { libc::posix_spawnattr_init(attributes.as_mut_ptr()) };
        check(rt, error)?;
        // SAFETY: successful initialization populated the attribute object.
        let mut attributes = unsafe { attributes.assume_init() };
        let mut actions = core::mem::MaybeUninit::uninit();
        // SAFETY: actions provides aligned writable storage for one file-actions object.
        let error = unsafe { libc::posix_spawn_file_actions_init(actions.as_mut_ptr()) };
        if error != 0 {
            // SAFETY: attributes was initialized above and has not been destroyed.
            unsafe {
                libc::posix_spawnattr_destroy(&raw mut attributes);
            }
            return Err(os_error(rt, error, Value::NONE, Value::NONE));
        }
        // SAFETY: successful initialization populated the file-actions object.
        Ok(Self {
            attributes,
            // SAFETY: successful initialization populated the file-actions object.
            actions: unsafe { actions.assume_init() },
            paths: Vec::new(),
        })
    }
}

impl Drop for SpawnState {
    fn drop(&mut self) {
        // SAFETY: both objects were initialized by new and are exclusively owned here.
        unsafe {
            libc::posix_spawnattr_destroy(&raw mut self.attributes);
            libc::posix_spawn_file_actions_destroy(&raw mut self.actions);
        }
    }
}

fn check(rt: &mut Rt, error: i32) -> PyResult<()> {
    if error == 0 {
        Ok(())
    } else {
        Err(os_error(rt, error, Value::NONE, Value::NONE))
    }
}

fn file_actions(rt: &mut Rt, state: &mut SpawnState, source: Value) -> PyResult<()> {
    if source.is_missing() || source.is_none() {
        return Ok(());
    }
    let values = match objects::typeops::sequence_tuple(rt, source) {
        Ok(values) => values,
        Err(_) if rt.catch(Exc::TypeError) => {
            return Err(rt.raise(Exc::TypeError, "file_actions must be a sequence or None"));
        }
        Err(error) => return Err(error),
    };
    let values = Gc::<tuple::Tuple>::downcast(values).expect("tuple");
    for index in 0..tuple::len(values) {
        let value = tuple::item(values, index);
        let Some(action) =
            Gc::<tuple::Tuple>::downcast(value).filter(|value| tuple::len(*value) != 0)
        else {
            return Err(rt.raise(
                Exc::TypeError,
                "Each file_actions element must be a non-empty tuple",
            ));
        };
        let tag = integer(rt, tuple::item(action, 0))?;
        let (count, name) = match tag {
            0 => (5, "open"),
            1 => (2, "close"),
            2 => (3, "dup2"),
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            3 => (2, "closefrom"),
            _ => return Err(rt.raise(Exc::TypeError, "Unknown file_actions identifier")),
        };
        if tuple::len(action) != count {
            return Err(rt.raise(
                Exc::TypeError,
                format!("A {name} file_action tuple must have {count} elements"),
            ));
        }
        let descriptor = fd(rt, tuple::item(action, 1))?;
        let error = match tag {
            0 => {
                let value = fspath_value(rt, tuple::item(action, 2))?;
                let value = path(rt, value, "posix_spawn", PathKind::Plain)?;
                let flags = fd(rt, tuple::item(action, 3))?;
                let mode = integer(rt, tuple::item(action, 4))? as libc::mode_t;
                // Keep the path alive even on platforms whose action object borrows it.
                state.paths.push(value.c);
                let pathname = state.paths.last().expect("pushed path").as_ptr();
                // SAFETY: state owns initialized actions; paths retains this terminated string.
                unsafe {
                    libc::posix_spawn_file_actions_addopen(
                        &raw mut state.actions,
                        descriptor,
                        pathname,
                        flags,
                        mode,
                    )
                }
            }
            1 => {
                // SAFETY: state owns initialized actions and descriptor is a scalar.
                unsafe {
                    libc::posix_spawn_file_actions_addclose(&raw mut state.actions, descriptor)
                }
            }
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            3 => {
                // SAFETY: state owns initialized actions; the lower descriptor is scalar.
                unsafe {
                    libc::posix_spawn_file_actions_addclosefrom_np(
                        &raw mut state.actions,
                        descriptor,
                    )
                }
            }
            _ => {
                let target = fd(rt, tuple::item(action, 2))?;
                // SAFETY: state owns initialized actions and both descriptors are scalar.
                unsafe {
                    libc::posix_spawn_file_actions_adddup2(
                        &raw mut state.actions,
                        descriptor,
                        target,
                    )
                }
            }
        };
        check(rt, error)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Lookup {
    Exact,
    SearchPath,
}

fn spawn(rt: &mut Rt, args: &[Value], names: Value, lookup: Lookup) -> PyResult<Value> {
    let function = match lookup {
        Lookup::Exact => "posix_spawn",
        Lookup::SearchPath => "posix_spawnp",
    };
    let keyword_count = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let positional = args.len() - keyword_count;
    // Argument Clinic checks the total count before the positional one.
    if args.len() > 10 {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() takes at most 10 arguments ({} given)",
                args.len()
            ),
        ));
    }
    if positional != 3 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{function}() takes exactly 3 positional arguments ({positional} given)"),
        ));
    }
    if let Some(keywords) = Gc::<tuple::Tuple>::downcast(names) {
        for index in 0..tuple::len(keywords) {
            let key = tuple::item(keywords, index);
            if ["path", "argv", "env"]
                .iter()
                .any(|name| crate::module::name_is(key, name))
            {
                let key = Gc::<string::Str>::downcast(key).expect("keyword string");
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("{function}() got an unexpected keyword argument '{}'", *key),
                ));
            }
        }
    }
    let [
        value,
        arguments,
        environment,
        actions,
        group,
        reset,
        session,
        mask,
        definitions,
        scheduler,
    ] = bind(
        rt,
        function,
        args,
        names,
        [
            "path",
            "argv",
            "env",
            "file_actions",
            "setpgroup",
            "resetids",
            "setsid",
            "setsigmask",
            "setsigdef",
            "scheduler",
        ],
        3,
        3,
    )?;
    let value = path(rt, value, function, PathKind::Plain)?;
    let argument_strings = descriptors::argv(rt, arguments, function)?;
    let variables = if environment.is_none() {
        private_env_cstrings(rt)
    } else {
        Some(descriptors::environment_argv(rt, environment, function)?)
    };
    let mut state = SpawnState::new(rt)?;
    let private_cwd = private_cwd_cstring(rt);
    if let Some(dir) = &private_cwd {
        // Add `chdir` before user `file_actions` so relative `POSIX_SPAWN_OPEN` paths and the
        // child itself both use this interpreter's private cwd (ADR 0207).
        state.paths.push(dir.clone());
        let dir_ptr = state.paths.last().expect("pushed cwd").as_ptr();
        #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
        {
            // SAFETY: `state.actions` is initialized and `state.paths` retains `dir`.
            let error =
                unsafe { libc::posix_spawn_file_actions_addchdir_np(&raw mut state.actions, dir_ptr) };
            check(rt, error)?;
        }
        #[cfg(not(any(target_os = "macos", all(target_os = "linux", target_env = "gnu"))))]
        let _ = dir_ptr;
    }
    file_actions(rt, &mut state, actions)?;
    let mut flags = 0;
    if !group.is_missing() && !group.is_none() {
        let group = fd(rt, group)? as libc::pid_t;
        // SAFETY: attributes is initialized and group is a scalar process group ID.
        let error = unsafe { libc::posix_spawnattr_setpgroup(&raw mut state.attributes, group) };
        check(rt, error)?;
        flags |= libc::POSIX_SPAWN_SETPGROUP;
    }
    if number::truthy(rt, default(reset, Value::FALSE))? {
        flags |= libc::POSIX_SPAWN_RESETIDS;
    }
    if number::truthy(rt, default(session, Value::FALSE))? {
        #[cfg(target_os = "macos")]
        {
            // Darwin provides this flag since macOS 10.15; libc omits its constant.
            flags |= 0x0400;
        }
        #[cfg(target_os = "linux")]
        {
            flags |= i32::from(libc::POSIX_SPAWN_SETSID);
        }
    }
    if !mask.is_missing() {
        let mask = crate::stdlib::signal::convert_mask(rt, mask)?;
        // SAFETY: mask is initialized and attributes is an initialized attribute object.
        let error =
            // SAFETY: mask is initialized and attributes is an initialized attribute object.
            unsafe { libc::posix_spawnattr_setsigmask(&raw mut state.attributes, &raw const mask) };
        check(rt, error)?;
        flags |= libc::POSIX_SPAWN_SETSIGMASK;
    }
    if !definitions.is_missing() {
        let definitions = crate::stdlib::signal::convert_mask(rt, definitions)?;
        // SAFETY: definitions is initialized and attributes is an initialized attribute object.
        let error = unsafe {
            libc::posix_spawnattr_setsigdefault(&raw mut state.attributes, &raw const definitions)
        };
        check(rt, error)?;
        flags |= libc::POSIX_SPAWN_SETSIGDEF;
    }
    if !scheduler.is_missing() && !scheduler.is_none() {
        if Gc::<tuple::Tuple>::downcast(scheduler).is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                format!("{function}: scheduler must be a tuple or None"),
            ));
        }
        #[cfg(target_os = "linux")]
        {
            flags |= scheduler_flags(rt, &mut state, scheduler)?;
        }
        #[cfg(not(target_os = "linux"))]
        return Err(rt.raise(
            Exc::NotImplementedError,
            "The scheduler option is not supported in this system.",
        ));
    }
    // SAFETY: attributes is initialized and flags contains only supported spawn flags.
    let error = unsafe {
        libc::posix_spawnattr_setflags(&raw mut state.attributes, flags as libc::c_short)
    };
    check(rt, error)?;
    super::audit(rt, "os.posix_spawn", &[value.value, arguments, environment])?;
    let mut arguments: Vec<_> = argument_strings
        .iter()
        .map(|value| value.as_ptr().cast_mut())
        .collect();
    arguments.push(core::ptr::null_mut());
    // `environ` is read with the GIL held only: the spawn below runs without it.
    let variables = variables.unwrap_or_else(inherited_environment);
    let mut environment_pointers: Vec<_> = variables
        .iter()
        .map(|value| value.as_ptr().cast_mut())
        .collect();
    environment_pointers.push(core::ptr::null_mut());
    // Resolve the executable path against private cwd / private PATH when private OS state
    // is active (ADR 0207).
    let has_slash = value.c.as_bytes().contains(&b'/');
    // SAFETY: native POSIX entry points receive the executing interpreter's runtime.
    let has_private_env = unsafe { VmThread::from_rt(rt) }.private_env().is_some();
    let search_private_path =
        matches!(lookup, Lookup::SearchPath) && !has_slash && (private_cwd.is_some() || has_private_env);
    let candidates: Vec<CString> = if search_private_path {
        let search = if has_private_env {
            private_env_lookup(rt, b"PATH")?.unwrap_or_else(|| b"/bin:/usr/bin".to_vec())
        } else {
            std::env::var_os("PATH")
                .map(|v| std::os::unix::ffi::OsStrExt::as_bytes(v.as_os_str()).to_vec())
                .unwrap_or_else(|| b"/bin:/usr/bin".to_vec())
        };
        let file = value.c.as_bytes();
        let mut out = Vec::new();
        for dir in search.split(|&b| b == b':') {
            let entry = if dir.is_empty() { b"." } else { dir };
            let mut full = Vec::with_capacity(entry.len() + 1 + file.len());
            full.extend_from_slice(entry);
            if entry != b"/" && !entry.ends_with(b"/") {
                full.push(b'/');
            }
            full.extend_from_slice(file);
            if let Ok(candidate) = CString::new(full) {
                out.push(resolve_path_cstring(rt, candidate));
            }
        }
        out
    } else if matches!(lookup, Lookup::Exact) || has_slash {
        vec![resolve_at(rt, &value.c, libc::AT_FDCWD).into_owned()]
    } else {
        Vec::new()
    };
    let name: &CStr = &value.c;
    // SAFETY: the pointers address the initialized spawn state and the null-terminated
    // argument and environment arrays, whose CStrings this frame owns; nothing else uses
    // them until the spawn returns.
    let inputs = unsafe {
        release::Detached::new((
            &raw const state.actions,
            &raw const state.attributes,
            arguments.as_ptr(),
            environment_pointers.as_ptr(),
        ))
    };
    // The spawn waits until the child has exec'd (vfork semantics), so it runs with the GIL
    // released.
    let spawned = release::released(rt, || {
        let (actions, attributes, arguments, environment) = inputs.into_inner();
        let mut pid = 0;
        if search_private_path {
            let mut saved = 0;
            let mut last_err = libc::ENOENT;
            for candidate in &candidates {
                // SAFETY: as for `inputs`; `candidate` is a live NUL-terminated CString.
                last_err = unsafe {
                    libc::posix_spawn(
                        &raw mut pid,
                        candidate.as_ptr(),
                        actions,
                        attributes,
                        arguments,
                        environment,
                    )
                };
                if last_err == 0 {
                    return Ok(pid);
                }
                if saved == 0 && last_err != libc::ENOENT && last_err != libc::ENOTDIR {
                    saved = last_err;
                }
            }
            return Err(if saved != 0 { saved } else { last_err });
        }
        // SAFETY: as for `inputs`; POSIX spawn returns only after consuming these inputs.
        let error = unsafe {
            match lookup {
                Lookup::Exact => libc::posix_spawn(
                    &raw mut pid,
                    candidates[0].as_ptr(),
                    actions,
                    attributes,
                    arguments,
                    environment,
                ),
                Lookup::SearchPath if has_slash => libc::posix_spawn(
                    &raw mut pid,
                    candidates[0].as_ptr(),
                    actions,
                    attributes,
                    arguments,
                    environment,
                ),
                Lookup::SearchPath => libc::posix_spawnp(
                    &raw mut pid,
                    name.as_ptr(),
                    actions,
                    attributes,
                    arguments,
                    environment,
                ),
            }
        };
        if error == 0 { Ok(pid) } else { Err(error) }
    });
    let pid = spawned.map_err(|error| os_error(rt, error, value.value, Value::NONE))?;
    int::from_i64(rt, i64::from(pid))
}

/// A copy of the process environment (`environ`), taken with the GIL held so a spawn running
/// without it does not race `os.putenv`/`os.unsetenv` in another thread.
pub(super) fn inherited_environment() -> Vec<CString> {
    #[cfg(target_os = "macos")]
    // SAFETY: Darwin supplies the current process environment.
    let mut entry = unsafe { *libc::_NSGetEnviron() }.cast_const();
    #[cfg(not(target_os = "macos"))]
    let mut entry = {
        unsafe extern "C" {
            static mut environ: *mut *mut libc::c_char;
        }
        // SAFETY: libc owns the process environment; its writers run with the GIL held.
        unsafe { environ }.cast_const()
    };
    let mut copy = Vec::new();
    if entry.is_null() {
        return copy;
    }
    // SAFETY: the environment is a null-terminated array of NUL-terminated strings, which
    // does not change while the GIL is held.
    unsafe {
        while !(*entry).is_null() {
            copy.push(CStr::from_ptr(*entry).to_owned());
            entry = entry.add(1);
        }
    }
    copy
}

fn posix_spawn(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    spawn(rt, args, names, Lookup::Exact)
}

fn posix_spawnp(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    spawn(rt, args, names, Lookup::SearchPath)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("posix_spawn", NativeFn::Keywords(posix_spawn)),
    MethodDef::method("posix_spawnp", NativeFn::Keywords(posix_spawnp)),
];
