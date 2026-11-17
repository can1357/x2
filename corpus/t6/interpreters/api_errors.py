# tier: 6
# features: py315, interpreters
# expect: stdout
import _interpreters as I


def attempt(label, func, *args, **kwargs):
    try:
        result = func(*args, **kwargs)
    except Exception as exc:
        print(label, '->', type(exc).__name__, exc)
    else:
        print(label, '=>', result)


attempt('whence 99', I.whence, 99)
attempt('whence -1', I.whence, -1)
attempt('whence str', I.whence, 'x')
attempt('whence float', I.whence, 1.5)
attempt('whence huge', I.whence, 2 ** 70)
attempt('destroy main', I.destroy, 0)
attempt('destroy unknown', I.destroy, 999)
attempt('exec main', I.exec, 0, 'pass')
attempt('restrict exec main', I.exec, 0, 'pass', restrict=True)
attempt('restrict destroy main', I.destroy, 0, restrict=True)
attempt('restrict config main', I.get_config, 0, restrict=True)
attempt('restrict running main', I.is_running, 0, restrict=True)
attempt('restrict attrs main', I.set___main___attrs, 0, {'x': 1}, restrict=True)
attempt('config bogus', I.create, 'bogus')
attempt('config int', I.create, 5)
attempt('config empty', I.create, 'empty')
attempt('new_config gil', I.new_config, gil='bogus')
attempt('new_config extra', I.new_config, spam=1)
attempt('new_config extras', I.new_config, a=1, b=2)
attempt('new_config type', I.new_config, allow_fork=1)
attempt('new_config gil type', I.new_config, gil=5)
attempt('new_config name type', I.new_config, 1)


class Config:
    pass


partial = Config()
partial.__dict__.update(vars(I.new_config()))
del partial.gil
attempt('config missing key', I.create, partial)

try:
    I.create('empty')
except I.InterpreterError as exc:
    print('context:', repr(exc.__context__), exc.__cause__)

