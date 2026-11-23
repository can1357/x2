"""x2's adjustment of `venv` (x2 ADR 0177).

An x2 installation may carry pip's site configuration file, `<prefix>/pip.conf`, naming x2's
wheel index (`cargo x dist --wheel-index URL`). pip reads `<sys.prefix>/pip.conf`, which in a
virtual environment is the environment's own, so x2's importer passes `venv` to `adjust` once
its code has run, and the environments it creates get a copy of the installation's file.
"""

import os
import shutil
import sys


def adjust(venv):
    """Makes `venv.EnvBuilder.create_configuration` copy `<sys.base_prefix>/pip.conf`.

    The copy is made when the environment has no `pip.conf` of its own (`--upgrade` and
    `--system-site-packages` write the configuration again). A module without
    `EnvBuilder.create_configuration` is left alone.
    """
    builder = getattr(venv, "EnvBuilder", None)
    original = getattr(builder, "create_configuration", None)
    if original is None:
        return

    def create_configuration(self, context):
        original(self, context)
        source = os.path.join(sys.base_prefix, "pip.conf")
        target = os.path.join(context.env_dir, "pip.conf")
        if os.path.isfile(source) and not os.path.exists(target):
            shutil.copyfile(source, target)

    create_configuration.__doc__ = original.__doc__
    create_configuration.__qualname__ = original.__qualname__
    create_configuration.__wrapped__ = original
    builder.create_configuration = create_configuration
