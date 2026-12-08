import ast
import builtins
import importlib.util
import json
import os
import sys

try:
    sys.stdin.reconfigure(encoding='utf-8')
    sys.stdout.reconfigure(encoding='utf-8')
except Exception:
    pass


class Done(BaseException):
    def __init__(self, result):
        super().__init__()
        self.result = result


def require_version():
    if sys.version_info < (3, 9):
        raise RuntimeError('Python AST generation requires Python 3.9 or newer')


def decode(value):
    if isinstance(value, list):
        return [decode(item) for item in value]
    if not isinstance(value, dict):
        return value
    kind = value.get('_type')
    cls = getattr(ast, kind, None)
    if not isinstance(cls, type) or not issubclass(cls, ast.AST):
        raise ValueError('Invalid AST node')
    fields = {key: decode(item) for key, item in value.items() if key != '_type'}
    if 'type_params' not in cls._fields and fields.get('type_params') == []:
        fields.pop('type_params')
    if any(key not in cls._fields for key in fields):
        raise ValueError('Invalid AST field')
    return cls(**fields)


def op_unparse(payload):
    tree = ast.fix_missing_locations(decode(payload))
    compile(tree, '<jev-ast>', 'exec')
    source = ast.unparse(tree)
    if source:
        source += '\n'
    compile(ast.parse(source), '<jev-source>', 'exec')
    return source


def op_source(payload):
    compile(ast.parse(payload), '<jev>', 'exec')
    return None


_project_root = None


def op_project(payload):
    global _project_root
    root = payload['root']
    paths = payload['paths']
    if _project_root is not None and _project_root in sys.path:
        sys.path.remove(_project_root)
        sys.path_importer_cache.pop(_project_root, None)
    for top in sorted({p.split('/')[0].removesuffix('.py') for p in paths}):
        if importlib.util.find_spec(top) is not None:
            raise ValueError(f'{top} shadows an installed module')
    sys.path.insert(0, root)
    _project_root = root

    def local(parts):
        base = os.path.join(root, *parts)
        if os.path.isfile(base + '.py'):
            return base + '.py'
        if os.path.isdir(base) and os.path.isfile(os.path.join(base, '__init__.py')):
            return os.path.join(base, '__init__.py')
        return None

    def resolve(name, where):
        parts = name.split('.')
        if local(parts[:1]) is None:
            if importlib.util.find_spec(parts[0]) is None:
                raise ValueError(f'{where}: cannot resolve import {name}')
            return None
        for i in range(1, len(parts) + 1):
            if local(parts[:i]) is None:
                raise ValueError(f'{where}: cannot resolve import {name}')
        return local(parts)

    def exported(path):
        names = set()
        for stmt in ast.parse(open(path, encoding='utf-8').read()).body:
            if isinstance(stmt, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                names.add(stmt.name)
            elif isinstance(stmt, ast.Assign):
                names.update(t.id for t in stmt.targets if isinstance(t, ast.Name))
            elif isinstance(stmt, (ast.Import, ast.ImportFrom)):
                names.update((a.asname or a.name).split('.')[0] for a in stmt.names)
        return names

    def check(path, tree):
        for stmt in ast.walk(tree):
            if isinstance(stmt, ast.Import):
                for a in stmt.names:
                    resolve(a.name, path)
            elif isinstance(stmt, ast.ImportFrom):
                if stmt.level:
                    raise ValueError(f'{path}: relative imports are not supported')
                target = resolve(stmt.module, path)
                if target is None:
                    continue
                if target.endswith('__init__.py'):
                    for a in stmt.names:
                        if a.name != '*' and a.name not in exported(target) and local(stmt.module.split('.') + [a.name]) is None:
                            raise ValueError(f'{path}: {stmt.module} has no name {a.name}')
                else:
                    names = exported(target)
                    for a in stmt.names:
                        if a.name != '*' and a.name not in names:
                            raise ValueError(f'{path}: {stmt.module} has no name {a.name}')

    for path in paths:
        source = open(os.path.join(root, path), encoding='utf-8').read()
        try:
            tree = ast.parse(source, path)
        except SyntaxError as err:
            raise ValueError(f'{path}: {err.msg} (line {err.lineno})')
        compile(tree, path, 'exec')
    for path in paths:
        check(path, ast.parse(open(os.path.join(root, path), encoding='utf-8').read(), path))
    return None


def op_candidate(spec):
    def done(reason, symbol=None):
        raise Done({'reason': reason, 'symbol': symbol} if symbol else {'reason': reason})

    try:
        tree = ast.parse(spec['source'])
        compile(tree, '<candidate>', 'exec')
    except Exception:
        done('compile')
    fn = next((n for n in tree.body if isinstance(n, ast.FunctionDef) and n.name == spec['name']), None)
    if fn is None:
        done('compile')
    defined = set(dir(builtins)) | set(spec['params']) | set(spec['peers']) | {spec['name']}
    for n in ast.walk(fn):
        if isinstance(n, ast.Name) and isinstance(n.ctx, ast.Store):
            defined.add(n.id)
        elif isinstance(n, (ast.Import, ast.ImportFrom)):
            defined.update((a.asname or a.name).split('.')[0] for a in n.names)
        elif isinstance(n, ast.FunctionDef):
            defined.add(n.name)
            defined.update(a.arg for a in n.args.args)
        elif isinstance(n, ast.ExceptHandler) and n.name:
            defined.add(n.name)
    for n in ast.walk(fn):
        if isinstance(n, ast.Name) and isinstance(n.ctx, ast.Load) and n.id not in defined:
            done('undefined', n.id)
    for n in ast.walk(fn):
        if isinstance(n, ast.Call) and isinstance(n.func, ast.Name) and n.func.id in spec['peers'] and (len(n.args) != spec['peers'][n.func.id] or n.keywords):
            done('arity', n.func.id)
    if spec['wantsReturn'] and not any(isinstance(n, ast.Return) and n.value is not None for n in ast.walk(fn)):
        done('return')
    done('ok')


def dispatch(op, payload):
    require_version()
    if op == 'unparse':
        return op_unparse(payload)
    if op == 'source':
        return op_source(payload)
    if op == 'project':
        return op_project(payload)
    if op == 'candidate':
        return op_candidate(payload)
    raise ValueError('Unknown serializer operation: ' + str(op))


for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    request_id = None
    try:
        request = json.loads(line)
        request_id = request.get('id')
        response = {'id': request_id, 'ok': True, 'result': dispatch(request['op'], request.get('payload'))}
    except Done as done:
        response = {'id': request_id, 'ok': True, 'result': done.result}
    except Exception as error:
        response = {'id': request_id, 'ok': False, 'error': str(error)}
    sys.stdout.write(json.dumps(response) + '\n')
    sys.stdout.flush()
