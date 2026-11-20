//! `pwd` and `grp` for the current user and group, against CPython 3.15.2.
//!
//! By-design budget: two Match-driver interpreters: one stdlib program (`pathlib`,
//! `posixpath`) without GC stress, one native-only lookup program under GC stress.

mod support;

use std::sync::Mutex;

use objects::{Gc, dict, intern};
use vm::{Driver, VmThread, call, function};

/// Serialises this target's interpreters: they iterate the process-wide password and group databases.
static PROCESS: Mutex<()> = Mutex::new(());

fn interpreter(stress: bool) -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(Driver::Match, false, stress));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "pwd", builtins::stdlib::pwd::init);
    vm::import::register_native(vm, "grp", builtins::stdlib::grp::init);
    interp
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<pwd_grp test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("namespace");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let main = intern::intern_static(&mut vm.rt, "__main__").expect("main");
    dict::setitem(&mut vm.rt, namespace, key, main).expect("module name");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

/// Entries, struct sequences and CPython's exact errors, plus `pathlib`/`expanduser`.
#[test]
fn password_and_group_databases_match_cpython() {
    let _guard = PROCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    run(
        vm,
        r#"
import grp
import os
import pwd
assert pwd.__doc__.startswith('This module provides access to the Unix password database.'), "pwd.__doc__.startswith('This module provides access to the Unix password database.')"
assert pwd.struct_passwd.__module__ == 'pwd' and pwd.struct_passwd.n_fields == 7, "pwd.struct_passwd.__module__ == 'pwd' and pwd.struct_passwd.n_fields == 7"
entry = pwd.getpwuid(os.getuid())
assert type(entry) is pwd.struct_passwd and len(entry) == 7, 'type(entry) is pwd.struct_passwd and len(entry) == 7'
assert entry.pw_uid == entry[2] == os.getuid(), 'entry.pw_uid == entry[2] == os.getuid()'
assert all((isinstance(entry[i], str) for i in (0, 1, 4, 5, 6))), 'all(isinstance(entry[i], str) for i in (0, 1, 4, 5, 6))'
assert (got := pwd.getpwnam(entry.pw_name)) == entry, ('pwd.getpwnam(entry.pw_name) == entry', got)
assert repr(entry).startswith("pwd.struct_passwd(pw_name='"), 'repr(entry).startswith("pwd.struct_passwd(pw_name=\'")'
root = pwd.getpwuid(0)
assert root.pw_name == 'root' and root.pw_uid == 0 and (root.pw_gid == 0), "root.pw_name == 'root' and root.pw_uid == 0 and root.pw_gid == 0"
everyone = pwd.getpwall()
assert type(everyone) is list and all((type(e) is pwd.struct_passwd for e in everyone)), 'type(everyone) is list and all(type(e) is pwd.struct_passwd for e in everyone)'
assert any((e.pw_uid == 0 for e in everyone)), 'any(e.pw_uid == 0 for e in everyone)'

def error(call, *args, **kwargs):
    try:
        call(*args, **kwargs)
    except Exception as e:
        return f'{type(e).__name__}: {e}'
    raise AssertionError(call)
assert (got := error(pwd.getpwuid, -5)) == "KeyError: 'getpwuid(): uid not found'", ('error(pwd.getpwuid, -5) == "KeyError: \'getpwuid(): uid not found\'"', got)
assert (got := error(pwd.getpwuid, 2 ** 40)) == "KeyError: 'getpwuid(): uid not found'", ('error(pwd.getpwuid, 2**40) == "KeyError: \'getpwuid(): uid not found\'"', got)
assert (got := error(pwd.getpwuid, 99999)) == "KeyError: 'getpwuid(): uid not found: 99999'", ('error(pwd.getpwuid, 99999) == "KeyError: \'getpwuid(): uid not found: 99999\'"', got)
assert (got := error(pwd.getpwuid, 'x')) == 'TypeError: uid should be integer, not str', ("error(pwd.getpwuid, 'x') == 'TypeError: uid should be integer, not str'", got)
assert (got := error(pwd.getpwuid, 1.5)) == 'TypeError: uid should be integer, not float', ("error(pwd.getpwuid, 1.5) == 'TypeError: uid should be integer, not float'", got)
assert (got := error(pwd.getpwnam, 'x2-no-such-user')) == 'KeyError: "getpwnam(): name not found: \'x2-no-such-user\'"', ('error(pwd.getpwnam, \'x2-no-such-user\') == "KeyError: \\"getpwnam(): name not found: \'x2-no-such-user\'\\""', got)
assert (got := error(pwd.getpwnam, 5)) == 'TypeError: getpwnam() argument must be str, not int', ("error(pwd.getpwnam, 5) == 'TypeError: getpwnam() argument must be str, not int'", got)
assert (got := error(pwd.getpwnam, 'a\x00b')) == 'ValueError: embedded null byte', ("error(pwd.getpwnam, 'a\\0b') == 'ValueError: embedded null byte'", got)
assert grp.struct_group.__module__ == 'grp' and grp.struct_group.n_fields == 4, "grp.struct_group.__module__ == 'grp' and grp.struct_group.n_fields == 4"
group = grp.getgrgid(os.getgid())
assert type(group) is grp.struct_group and group.gr_gid == group[2] == os.getgid(), 'type(group) is grp.struct_group and group.gr_gid == group[2] == os.getgid()'
assert isinstance(group.gr_name, str) and type(group.gr_mem) is list, 'isinstance(group.gr_name, str) and type(group.gr_mem) is list'
assert all((isinstance(member, str) for member in group.gr_mem)), 'all(isinstance(member, str) for member in group.gr_mem)'
assert (got := grp.getgrnam(group.gr_name)) == group, ('grp.getgrnam(group.gr_name) == group', got)
assert grp.getgrgid(id=os.getgid()) == group and grp.getgrnam(name=group.gr_name) == group, 'grp.getgrgid(id=os.getgid()) == group and grp.getgrnam(name=group.gr_name) == group'
assert (got := grp.getgrgid(0).gr_gid) == 0, ('grp.getgrgid(0).gr_gid == 0', got)
assert all((type(g) is grp.struct_group for g in grp.getgrall())), 'all(type(g) is grp.struct_group for g in grp.getgrall())'
assert (got := error(grp.getgrgid, 99999)) == "KeyError: 'getgrgid(): gid not found: 99999'", ('error(grp.getgrgid, 99999) == "KeyError: \'getgrgid(): gid not found: 99999\'"', got)
assert (got := error(grp.getgrgid, 2 ** 40)) == 'OverflowError: gid is less than minimum', ("error(grp.getgrgid, 2**40) == 'OverflowError: gid is less than minimum'", got)
assert (got := error(grp.getgrgid, 'x')) == 'TypeError: gid should be integer, not str', ("error(grp.getgrgid, 'x') == 'TypeError: gid should be integer, not str'", got)
assert (got := error(grp.getgrnam, 'x2-no-such-group')) == 'KeyError: "getgrnam(): name not found: \'x2-no-such-group\'"', ('error(grp.getgrnam, \'x2-no-such-group\') == "KeyError: \\"getgrnam(): name not found: \'x2-no-such-group\'\\""', got)
assert (got := error(grp.getgrnam, 5)) == "TypeError: getgrnam() argument 'name' must be str, not int", ('error(grp.getgrnam, 5) == "TypeError: getgrnam() argument \'name\' must be str, not int"', got)
assert (got := error(grp.getgrnam, 'a\x00b')) == 'ValueError: embedded null byte', ("error(grp.getgrnam, 'a\\0b') == 'ValueError: embedded null byte'", got)
assert (got := error(grp.getgrgid)) == "TypeError: getgrgid() missing required argument 'id' (pos 1)", ('error(grp.getgrgid) == "TypeError: getgrgid() missing required argument \'id\' (pos 1)"', got)
assert (got := error(grp.getgrgid, 0, 1)) == 'TypeError: getgrgid() takes at most 1 argument (2 given)', ("error(grp.getgrgid, 0, 1) == 'TypeError: getgrgid() takes at most 1 argument (2 given)'", got)
assert (got := error(grp.getgrgid, x=1)) == "TypeError: getgrgid() missing required argument 'id' (pos 1)", ('error(grp.getgrgid, x=1) == "TypeError: getgrgid() missing required argument \'id\' (pos 1)"', got)
import pathlib
assert (got := pathlib.Path('/').owner()) == pwd.getpwuid(os.stat('/').st_uid).pw_name, ("pathlib.Path('/').owner() == pwd.getpwuid(os.stat('/').st_uid).pw_name", got)
assert (got := pathlib.Path('/').group()) == grp.getgrgid(os.stat('/').st_gid).gr_name, ("pathlib.Path('/').group() == grp.getgrgid(os.stat('/').st_gid).gr_name", got)
assert os.path.expanduser('~' + entry.pw_name) == entry.pw_dir.rstrip('/') or entry.pw_dir == '/', "os.path.expanduser('~' + entry.pw_name) == entry.pw_dir.rstrip('/') or entry.pw_dir == '/'"
"#,
    );
}

/// Struct sequences and member lists built under GC stress.
#[test]
fn native_lookups_keep_entries_rooted_under_gc_stress() {
    let _guard = PROCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter(true);
    let vm = interp.main_context_mut();
    run(
        vm,
        r"
import grp
import os
import pwd
entry = pwd.getpwuid(os.getuid())
assert (got := pwd.getpwnam(entry.pw_name)) == entry, ('pwd.getpwnam(entry.pw_name) == entry', got)
group = grp.getgrgid(os.getgid())
assert (got := grp.getgrnam(group.gr_name)) == group, ('grp.getgrnam(group.gr_name) == group', got)
assert len(pwd.getpwall()) > 0 and len(grp.getgrall()) > 0, 'len(pwd.getpwall()) > 0 and len(grp.getgrall()) > 0'
",
    );
}
