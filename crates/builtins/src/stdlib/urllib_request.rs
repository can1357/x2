//! `urllib.request`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.12; ADR 0217).
//!
//! The source's imports, functions and classes are the members file
//! `urllib_request/members.py`, the platform's proxy functions under the source's
//! conditions. Its `base64`, `contextlib`, `hashlib`, `string` and `tempfile` imports, used
//! only inside functions, are `lazy import`s, and so is `ssl`: `_have_ssl` says whether the
//! interpreter can find `_ssl`, without loading OpenSSL for plain HTTP. `__all__` (with
//! `HTTPSHandler` when `http.client` has `HTTPSConnection`), `__version__`, the module's
//! caches and patterns, and the default `getproxies`/`proxy_bypass` are bound in Rust.
//! `urlopen` builds the shared default opener under `_opener_lock`, so concurrent first
//! calls make one opener (x2's behavior since its owned copy of the module).

use objects::PyResult;
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, call, import, lookup, members, reserve, str_list, take};

/// The `urllib.request` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "urllib.request",
    doc: Some(DOC),
    imports: &[],
    natives: &[],
    exec,
};

/// The module docstring.
const DOC: &str = "An extensible library for opening URLs using a variety of protocols\n\nThe simplest way to use this module is to call the urlopen function,\nwhich accepts a string containing a URL or a Request object (described\nbelow).  It opens the URL and returns the results as file-like\nobject; the returned object has some extra methods described below.\n\nThe OpenerDirector manages a collection of Handler objects that do\nall the actual work.  Each Handler implements a particular protocol or\noption.  The OpenerDirector is a composite object that invokes the\nHandlers needed to open the requested URL.  For example, the\nHTTPHandler performs HTTP GET and POST requests and deals with\nnon-error returns.  The HTTPRedirectHandler automatically deals with\nHTTP 301, 302, 303, 307, and 308 redirect errors, and the\nHTTPDigestAuthHandler deals with digest authentication.\n\nurlopen(url, data=None) -- Basic usage is the same as original\nurllib.  pass the url and optionally data to post to an HTTP URL, and\nget a file-like object back.  One difference is that you can also pass\na Request instance instead of URL.  Raises a URLError (subclass of\nOSError); for HTTP errors, raises an HTTPError, which can also be\ntreated as a valid response.\n\nbuild_opener -- Function that creates a new OpenerDirector instance.\nWill install the default handlers.  Accepts one or more Handlers as\narguments, either instances or Handler classes that it will\ninstantiate.  If one of the argument is a subclass of the default\nhandler, the argument will be installed instead of the default.\n\ninstall_opener -- Installs a new opener as the default opener.\n\nobjects of interest:\n\nOpenerDirector -- Sets up the User Agent as the Python-urllib client and manages\nthe Handler classes, while dealing with requests and responses.\n\nRequest -- An object that encapsulates the state of a request.  The\nstate can be as simple as the URL.  It can also include extra HTTP\nheaders, e.g. a User-Agent.\n\nBaseHandler --\n\ninternals:\nBaseHandler and parent\n_call_chain conventions\n\nExample usage:\n\nimport urllib.request\n\n# set up authentication info\nauthinfo = urllib.request.HTTPBasicAuthHandler()\nauthinfo.add_password(realm='PDQ Application',\n                      uri='https://mahler:8092/site-updates.py',\n                      user='klem',\n                      passwd='geheim$parole')\n\nproxy_support = urllib.request.ProxyHandler({\"http\" : \"http://ahad-haam:3128\"})\n\n# build a new opener that adds authentication and caching FTP handlers\nopener = urllib.request.build_opener(proxy_support, authinfo,\n                                     urllib.request.CacheFTPHandler)\n\n# install it\nurllib.request.install_opener(opener)\n\nf = urllib.request.urlopen('https://www.python.org/')\n";

/// `__all__` as the source starts it.
const ALL: [&str; 29] = [
    "Request",
    "OpenerDirector",
    "BaseHandler",
    "HTTPDefaultErrorHandler",
    "HTTPRedirectHandler",
    "HTTPCookieProcessor",
    "ProxyHandler",
    "HTTPPasswordMgr",
    "HTTPPasswordMgrWithDefaultRealm",
    "HTTPPasswordMgrWithPriorAuth",
    "AbstractBasicAuthHandler",
    "HTTPBasicAuthHandler",
    "ProxyBasicAuthHandler",
    "AbstractDigestAuthHandler",
    "HTTPDigestAuthHandler",
    "ProxyDigestAuthHandler",
    "HTTPHandler",
    "FileHandler",
    "FTPHandler",
    "CacheFTPHandler",
    "DataHandler",
    "UnknownHandler",
    "HTTPErrorProcessor",
    "urlopen",
    "install_opener",
    "build_opener",
    "pathname2url",
    "url2pathname",
    "getproxies",
];

/// The legacy names `__all__` ends with.
const LEGACY: [&str; 2] = ["urlretrieve", "urlcleanup"];

/// The module's names in the order the source binds them, before its platform's proxy
/// functions (`HTTPSHandler` only when `http.client` has `HTTPSConnection`).
const ORDER: [&str; 93] = [
    "base64",
    "bisect",
    "contextlib",
    "email",
    "hashlib",
    "http",
    "io",
    "os",
    "re",
    "socket",
    "string",
    "sys",
    "time",
    "tempfile",
    "URLError",
    "HTTPError",
    "ContentTooShortError",
    "urlparse",
    "urlsplit",
    "urljoin",
    "unwrap",
    "quote",
    "unquote",
    "_splittype",
    "_splithost",
    "_splitport",
    "_splituser",
    "_splitpasswd",
    "_splitattr",
    "_splitvalue",
    "_splittag",
    "unquote_to_bytes",
    "urlunparse",
    "addinfourl",
    "addclosehook",
    "ssl",
    "_have_ssl",
    "__all__",
    "__version__",
    "_opener",
    "urlopen",
    "install_opener",
    "_url_tempfiles",
    "urlretrieve",
    "urlcleanup",
    "_cut_port_re",
    "request_host",
    "Request",
    "OpenerDirector",
    "build_opener",
    "BaseHandler",
    "HTTPErrorProcessor",
    "HTTPDefaultErrorHandler",
    "HTTPRedirectHandler",
    "_parse_proxy",
    "ProxyHandler",
    "HTTPPasswordMgr",
    "HTTPPasswordMgrWithDefaultRealm",
    "HTTPPasswordMgrWithPriorAuth",
    "AbstractBasicAuthHandler",
    "HTTPBasicAuthHandler",
    "ProxyBasicAuthHandler",
    "_randombytes",
    "AbstractDigestAuthHandler",
    "HTTPDigestAuthHandler",
    "ProxyDigestAuthHandler",
    "AbstractHTTPHandler",
    "HTTPHandler",
    "HTTPSHandler",
    "HTTPCookieProcessor",
    "UnknownHandler",
    "parse_keqv_list",
    "parse_http_list",
    "FileHandler",
    "_is_local_authority",
    "FTPHandler",
    "CacheFTPHandler",
    "DataHandler",
    "url2pathname",
    "pathname2url",
    "_localhost",
    "localhost",
    "_thishost",
    "thishost",
    "_ftperrors",
    "ftperrors",
    "_noheaders",
    "noheaders",
    "ftpwrapper",
    "getproxies_environment",
    "proxy_bypass_environment",
    "_proxy_bypass_macosx_sysconf",
    "_proxy_bypass_winreg_override",
];

/// Builds `urllib.request` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    let client = import(vm, "http.client")?;
    let https = has_attr(vm, client, "HTTPSConnection")?;
    let order: Vec<&'static str> = ORDER
        .iter()
        .copied()
        .filter(|&name| https || name != "HTTPSHandler")
        .collect();
    reserve(vm, namespace, &order)?;
    let ssl = https || super::http_client::ssl_available(vm)?;
    bind(vm, namespace, "_have_ssl", Value::from_bool(ssl))?;
    let all = str_list(vm, &ALL)?;
    super::port::extend_strs(vm, all, &LEGACY)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    // __version__ = '%d.%d' % sys.version_info[:2]
    let sys = import(vm, "sys")?;
    let info = attr(vm, sys, "version_info")?;
    let major = objects::container::getitem(&mut vm.rt, info, Value::int(0).expect("zero"))?;
    let minor = objects::container::getitem(&mut vm.rt, info, Value::int(1).expect("one"))?;
    let (major, minor) = (
        objects::number::index(&mut vm.rt, major)?,
        objects::number::index(&mut vm.rt, minor)?,
    );
    let version = objects::string::from_str(
        &mut vm.rt,
        &format!("{}.{}", major.as_int(), minor.as_int()),
    )?;
    bind(vm, namespace, "__version__", version)?;
    bind(vm, namespace, "_opener", Value::NONE)?;
    let tempfiles = objects::list::from_slice(&mut vm.rt, &[])?;
    bind(vm, namespace, "_url_tempfiles", tempfiles)?;
    let re = import(vm, "re")?;
    let compile = attr(vm, re, "compile")?;
    let ascii = attr(vm, re, "ASCII")?;
    let pattern = objects::string::from_str(&mut vm.rt, ":\\d+$")?;
    let cut_port = call(vm, compile, &[pattern, ascii])?;
    bind(vm, namespace, "_cut_port_re", cut_port)?;
    let os = import(vm, "os")?;
    let urandom = attr(vm, os, "urandom")?;
    bind(vm, namespace, "_randombytes", urandom)?;
    for name in ["_localhost", "_thishost", "_ftperrors", "_noheaders"] {
        bind(vm, namespace, name, Value::NONE)?;
    }

    members::instantiate(vm, target, &members::URLLIB_REQUEST)?;

    if !ssl {
        take(vm, namespace, "ssl")?;
    }
    if https {
        let append = attr(vm, all.value(&vm.rt), "append")?;
        let name = objects::string::from_str(&mut vm.rt, "HTTPSHandler")?;
        call(vm, append, &[name])?;
    }
    // The source's `else:` of its platform choice: the environment's proxies.
    if lookup(vm, namespace, "getproxies")?.is_none() {
        let getproxies = lookup(vm, namespace, "getproxies_environment")?.expect("a member");
        bind(vm, namespace, "getproxies", getproxies)?;
        let bypass = lookup(vm, namespace, "proxy_bypass_environment")?.expect("a member");
        bind(vm, namespace, "proxy_bypass", bypass)?;
    }
    if lookup(vm, namespace, "_opener_lock")?.is_none() {
        let thread = import(vm, "_thread")?;
        let make = attr(vm, thread, "RLock")?;
        let lock = call(vm, make, &[])?;
        bind(vm, namespace, "_opener_lock", lock)?;
        if has_attr(vm, os, "register_at_fork")? {
            let register = attr(vm, os, "register_at_fork")?;
            let reinit = attr(vm, lock, "_at_fork_reinit")?;
            let keyword = objects::intern::intern_static(&mut vm.rt, "after_in_child")?;
            let names = objects::tuple::from_slice(&mut vm.rt, &[keyword])?;
            objects::call::call(&mut vm.rt, register, &[reinit], names)?;
        }
    }
    Ok(())
}

/// `hasattr(value, name)`.
fn has_attr(vm: &mut VmThread, value: Value, name: &'static str) -> PyResult<bool> {
    let key = objects::intern::intern_static(&mut vm.rt, name)?;
    Ok(objects::attribute::getattr_opt(&mut vm.rt, value, key)?.is_some())
}
