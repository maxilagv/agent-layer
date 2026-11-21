import sys, json, pathlib, hashlib, os, tempfile, stat, re, fnmatch

def secret(name):
    return name.startswith(('.env', '.layeragent-quarantine-')) or name in ('.layeragent', '.ssh', '.aws', '.gnupg', '.kube', '.netrc', '.npmrc', '.pypirc', '.git-credentials')

LIMIT = 16 * 1024 * 1024

class ToolError(Exception):
    pass

def bounded_read(file, limit=LIMIT):
    # O_NONBLOCK keeps open() from waiting on a FIFO or device; only regular
    # files are read. O_NOFOLLOW refuses a symlink swapped in after resolve().
    try:
        descriptor = os.open(file, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW | os.O_CLOEXEC)
    except OSError as error:
        raise ToolError(f'cannot open {file.name!r}: {error.strerror}') from None
    with os.fdopen(descriptor, 'rb') as source:
        info = os.fstat(source.fileno())
        if not stat.S_ISREG(info.st_mode):
            raise ToolError(f'{file.name!r} is not a regular file')
        if info.st_size > limit:
            raise ToolError('file exceeds read limit')
        raw = source.read(limit + 1)
    if len(raw) > limit:
        raise ToolError('file exceeds read limit')
    return raw

def run():
    args = json.load(sys.stdin)
    if not isinstance(args, dict):
        raise ToolError('arguments must be a JSON object')
    requested = args.get('path', '.')
    if not isinstance(requested, str):
        raise ToolError('path must be a string')
    if '\0' in requested:
        raise ToolError('path contains a NUL byte')
    return operate(args, requested)

def operate(args, requested):
    root = pathlib.Path.cwd().resolve()
    path = (root / requested).resolve()
    if not path.is_relative_to(root):
        raise ValueError('path leaves workspace')
    operation = sys.argv[1]
    parts = path.relative_to(root).parts
    if any(secret(p) for p in parts):
        raise ValueError('sensitive path')
    if operation in ('write_file', 'edit_file') and any(p in ('.git', '.agents', 'AGENTS.md', 'GEMINI.md') for p in parts):
        raise ValueError('protected metadata')

    if operation == 'read_file':
        raw = bounded_read(path)
        text = raw.decode('utf-8', errors='replace')
        offset = args.get('offset', 0)
        limit = min(args.get('limit', 16384), 65536)
        result = {'text': text[offset:offset + limit], 'offset': offset, 'characters': len(text), 'sha256': hashlib.sha256(raw).hexdigest()}
    elif operation in ('write_file', 'edit_file'):
        existed = path.exists()
        raw = bounded_read(path) if existed else b''
        if operation == 'write_file' and existed and 'expected_sha256' not in args:
            raise ValueError('read the existing file and supply expected_sha256 before replacing it')
        if 'expected_sha256' in args and hashlib.sha256(raw).hexdigest() != args['expected_sha256']:
            raise ValueError('file changed since it was read')
        text = args['content'] if operation == 'write_file' else raw.decode('utf-8')
        if operation == 'edit_file':
            if not args['old'] or text.count(args['old']) != 1:
                raise ValueError('old text must match exactly once')
            text = text.replace(args['old'], args['new'], 1)
        path.parent.mkdir(parents=True, exist_ok=True)
        temporary = None
        try:
            with tempfile.NamedTemporaryFile(mode='w', encoding='utf-8', dir=path.parent, prefix='.layeragent-write-', delete=False) as output:
                temporary = output.name
                output.write(text)
                output.flush()
                os.fsync(output.fileno())
            if existed:
                os.chmod(temporary, stat.S_IMODE(path.stat().st_mode) & 0o777)
            if path.exists() != existed or (existed and hashlib.sha256(bounded_read(path)).digest() != hashlib.sha256(raw).digest()):
                raise ValueError('file changed during editing')
            os.replace(temporary, path)
            temporary = None
        finally:
            if temporary is not None:
                os.unlink(temporary)
        result = {'written': str(path.relative_to(root)), 'sha256': hashlib.sha256(text.encode()).hexdigest()}
    else:
        results = []
        pattern = args.get('glob') or None
        def wanted(relative):
            # A pattern without a slash matches the file name at any depth.
            if pattern is None:
                return True
            return fnmatch.fnmatch(relative, pattern) or ('/' not in pattern and fnmatch.fnmatch(pathlib.PurePosixPath(relative).name, pattern))
        matcher = None
        if operation == 'search_files':
            flags = re.IGNORECASE if args.get('case_insensitive') else 0
            if args.get('regex'):
                matcher = re.compile(args['query'], flags).search
            elif flags:
                needle = args['query'].casefold()
                matcher = lambda line: needle in line.casefold()
            else:
                matcher = lambda line: args['query'] in line
        for directory, folders, files in os.walk(path, followlinks=False):
            folders[:] = [f for f in folders if not secret(f) and f not in ('.git', '.agents', 'node_modules', 'target') and not (pathlib.Path(directory) / f).is_symlink()]
            for name in files:
                file = pathlib.Path(directory) / name
                if file.is_symlink() or secret(name):
                    continue
                relative = file.relative_to(root).as_posix()
                if not wanted(relative):
                    continue
                if operation == 'list_files':
                    results.append(relative)
                elif stat.S_ISREG(file.lstat().st_mode) and file.lstat().st_size <= 1024 * 1024:
                    try:
                        text = bounded_read(file, 1024 * 1024).decode('utf-8')
                        for number, line in enumerate(text.splitlines(), 1):
                            if matcher(line):
                                results.append({'path': relative, 'line': number, 'text': line[:1024]})
                                if len(results) >= 200:
                                    break
                    except (UnicodeError, OSError, ToolError):
                        pass
                if len(results) >= 200:
                    break
            if len(results) >= 200:
                break
        result = {'results': results, 'limit': 200}
    return result

try:
    result = run()
except Exception as error:
    # A clean error result instead of a traceback; no internal frames.
    message = str(error) if isinstance(error, ToolError) else f'{type(error).__name__}: {error}'
    print(json.dumps({'error': message[:1000]}, ensure_ascii=False))
    sys.exit(1)
print(json.dumps(result, ensure_ascii=False))
