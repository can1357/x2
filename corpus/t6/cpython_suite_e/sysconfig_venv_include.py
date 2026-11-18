# tier: 6
# features: sysconfig, cpython_suite
# expect: stdout
# sysconfig.get_path() with `vars` naming the installation bases expands the scheme's
# include directory under those bases, as venv relies on (test_sysconfig
# test_posix_venv_scheme, test_nt_venv_scheme).
import os
import sysconfig

bases = ("base", "platbase", "installed_base", "installed_platbase")
vars = {base: "venv" for base in bases}
version = sysconfig._get_python_version_abi()
for scheme in ("posix_venv", "nt_venv", "posix_prefix"):
    include = sysconfig.get_path("include", scheme=scheme, vars=vars)
    platinclude = sysconfig.get_path("platinclude", scheme=scheme, vars=vars)
    scripts = sysconfig.get_path("scripts", scheme=scheme, vars=vars)
    print(scheme, include.replace(version, "<v>"), platinclude.replace(version, "<v>"),
          scripts, include.startswith("venv" + os.sep))
print(sorted(sysconfig.get_paths()) == sorted(sysconfig.get_paths(vars={})))
