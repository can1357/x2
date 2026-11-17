//! `grp`: the Unix group database (CPython's `Modules/grpmodule.c`).

use core::ffi::c_char;

use abi::Value;
use objects::structseq::{self, StructSeqField, StructSeqSpec};
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, list, repr, string, tuple};
use vm::{TypeKey, VmThread};

use super::posixsubprocess::{id_converter, id_value, internal};
use super::pwd::{fs_name, fs_string, lookup, name_not_found, not_found};

/// Registry identity of `grp.struct_group`.
pub static STRUCT_GROUP: TypeKey = TypeKey::new("grp.struct_group");

const MODULE_DOC: &str = "Access to the Unix group database.\n\nGroup entries are reported as 4-tuples containing the following fields\nfrom the group database, in order:\n\n  gr_name   - name of the group\n  gr_passwd - group password (encrypted); often empty\n  gr_gid    - numeric ID of the group\n  gr_mem    - list of members\n\nThe gid is an integer, name and password are strings.  (Note that most\nusers are not explicitly listed as members of the groups they are in\naccording to the password database.  Check both databases to get\ncomplete membership information.)";

static FIELDS: &[StructSeqField] = &[
    StructSeqField::named("gr_name", Some("group name")),
    StructSeqField::named("gr_passwd", Some("password")),
    StructSeqField::named("gr_gid", Some("group id")),
    StructSeqField::named("gr_mem", Some("group members")),
];

static METHODS: &[MethodDef] = &[
    MethodDef::method("getgrgid", NativeFn::Keywords(getgrgid)).with_doc(
        "getgrgid($module, /, id)\n--\n\nReturn the group database entry for the given numeric group ID.\n\nIf id is not valid, raise KeyError.",
    ),
    MethodDef::method("getgrnam", NativeFn::Keywords(getgrnam)).with_doc(
        "getgrnam($module, /, name)\n--\n\nReturn the group database entry for the given group name.\n\nIf name is not valid, raise KeyError.",
    ),
    MethodDef::method("getgrall", NativeFn::NoArgs(getgrall)).with_doc(
        "getgrall($module, /)\n--\n\nReturn a list of all available group entries, in arbitrary order.\n\nAn entry whose name starts with '+' or '-' represents an instruction\nto use YP/NIS and may not be accessible via getgrnam or getgrgid.",
    ),
];

/// Creates `grp`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "grp")?;
    let doc = string::from_str(&mut vm.rt, MODULE_DOC)?;
    crate::module::add(vm, module, "__doc__", doc)?;
    let ty = if let Some(ty) = vm.registered_type(&STRUCT_GROUP) {
        ty
    } else {
        let ty = structseq::new_type(
            &mut vm.rt,
            &StructSeqSpec {
                name: "struct_group",
                module: "grp",
                doc: Some(
                    "grp.struct_group: Results from getgr*() routines.\n\nThis object may be accessed either as a tuple of\n  (gr_name,gr_passwd,gr_gid,gr_mem)\nor via the object attributes as named in the above tuple.\n",
                ),
                fields: FIELDS,
                n_in_sequence: FIELDS.len(),
                constructible: true,
            },
        )?;
        vm.register_type(&STRUCT_GROUP, ty);
        ty
    };
    let value = ty.value(&vm.rt);
    crate::module::add(vm, module, "struct_group", value)?;
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(module)
}

/// Binds the single parameter `parameter` of a positional-or-keyword clinic function.
fn one_argument(
    rt: &mut Rt,
    function: &str,
    parameter: &str,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    if args.len() > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() takes at most 1 argument ({} given)",
                args.len()
            ),
        ));
    }
    let keyword = Gc::<tuple::Tuple>::downcast(names)
        .filter(|names| tuple::len(*names) == 1)
        .map(|names| tuple::item(names, 0));
    match (args.first(), keyword) {
        (Some(&value), None) => Ok(value),
        (Some(&value), Some(key)) if crate::module::name_is(key, parameter) => Ok(value),
        _ => Err(rt.raise(
            Exc::TypeError,
            format!("{function}() missing required argument '{parameter}' (pos 1)"),
        )),
    }
}

/// `grp.struct_group` for one database entry.
fn entry(rt: &mut Rt, entry: &libc::group) -> PyResult<Value> {
    let members = list::from_slice(rt, &[])?;
    let mut values = [Value::NONE, Value::NONE, Value::NONE, members];
    let mut range = abi::RootRange::new(values.as_ptr(), values.len());
    // SAFETY: `values` stays in place until the range is unlinked below.
    unsafe { rt.th.link_roots(&raw mut range) };
    let result = (|| {
        let items =
            Gc::<list::List>::exact(values[3]).ok_or_else(|| internal(rt, "member list"))?;
        // `gr_mem` entries may be misaligned (macOS libinfo packs them), so they are read
        // with unaligned loads, as CPython copies them with `memcpy`.
        let mut member: *const *mut c_char = entry.gr_mem;
        while !member.is_null() {
            // SAFETY: `gr_mem` is a NULL-terminated array of string pointers.
            let name = unsafe { member.read_unaligned() };
            if name.is_null() {
                break;
            }
            let name = fs_string(rt, name)?;
            list::append(rt, items, name)?;
            // SAFETY: the array continues until its NULL terminator.
            member = unsafe { member.add(1) };
        }
        values[0] = fs_string(rt, entry.gr_name)?;
        values[1] = fs_string(rt, entry.gr_passwd)?;
        values[2] = id_value(rt, entry.gr_gid)?;
        // SAFETY: native module calls receive their VmThread's runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        let ty = vm
            .registered_type(&STRUCT_GROUP)
            .ok_or_else(|| internal(&mut vm.rt, "grp.struct_group"))?;
        structseq::new(&mut vm.rt, ty, &values)
    })();
    // SAFETY: linked above.
    unsafe { rt.th.unlink_roots(&raw mut range) };
    result
}

fn getgrgid(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let id = one_argument(rt, "getgrgid", "id", args, names)?;
    let gid = id_converter(rt, id, "gid")?;
    let found = lookup(
        rt,
        libc::_SC_GETGR_R_SIZE_MAX,
        // SAFETY: every pointer is valid storage of the advertised size.
        |group, buffer, size, result| unsafe {
            libc::getgrgid_r(gid as libc::gid_t, group, buffer, size, result)
        },
        entry,
    )?;
    if let Some(value) = found {
        Ok(value)
    } else {
        let text = repr::to_str(rt, id)?;
        let text = Gc::<string::Str>::downcast(text).ok_or_else(|| internal(rt, "str()"))?;
        Err(not_found(
            rt,
            format!("getgrgid(): gid not found: {}", *text),
        ))
    }
}

fn getgrnam(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let name = one_argument(rt, "getgrnam", "name", args, names)?;
    if !rt.has_type_flags(name, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "getgrnam() argument 'name' must be str, not {}",
                crate::stdlib::posixsubprocess::argument_type(rt, name)
            ),
        ));
    }
    let encoded = fs_name(rt, name)?;
    let found = lookup(
        rt,
        libc::_SC_GETGR_R_SIZE_MAX,
        // SAFETY: every pointer is valid storage of the advertised size; the name is
        // NUL-terminated.
        |group, buffer, size, result| unsafe {
            libc::getgrnam_r(encoded.as_ptr(), group, buffer, size, result)
        },
        entry,
    )?;
    found.map_or_else(|| Err(name_not_found(rt, "getgrnam", name)), Ok)
}

fn getgrall(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::exact(result).ok_or_else(|| internal(rt, "list"))?;
    // SAFETY: the interpreter is single-threaded around these non-reentrant iterators.
    unsafe { libc::setgrent() };
    let outcome = (|| {
        loop {
            // SAFETY: as above; the entry stays valid until the next getgrent.
            let found = unsafe { libc::getgrent() };
            if found.is_null() {
                return Ok(());
            }
            // SAFETY: getgrent returned a valid entry.
            let value = entry(rt, unsafe { &*found })?;
            list::append(rt, items, value)?;
        }
    })();
    // SAFETY: closes the iteration started above.
    unsafe { libc::endgrent() };
    outcome.map(|()| result)
}
