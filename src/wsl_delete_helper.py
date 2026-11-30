# Fixed, embedded WSL deletion helper. No shell or user-supplied code.
import json
import os
import queue
import stat
import sys
import threading
import time


def send(event, **values):
    print(json.dumps(dict(event=event, **values), ensure_ascii=True), flush=True)


def valid(parts):
    return isinstance(parts, list) and bool(parts) and all(
        isinstance(p, str) and p not in ('', '.', '..') and '/' not in p and '\x00' not in p
        for p in parts)


request = json.loads(sys.stdin.readline())
parts = request['parts']
skipped = request['skipped']
if not valid(parts) or not isinstance(skipped, list) or not all(valid(p) for p in skipped):
    raise ValueError('Invalid WSL delete request')
if not all(hasattr(os, n) for n in ('O_NOFOLLOW', 'O_DIRECTORY')):
    raise RuntimeError('No safe directory-relative delete support')
# Build an exact, case-sensitive component trie before authorization. An
# ancestor marker covers its whole subtree; no string-prefix matching or
# repeated scan of all protected paths during recursive deletion.
protected_root = {}
for path in skipped:
    node = protected_root
    for component in path:
        if None in node:
            break
        node = node.setdefault(component, {})
    else:
        node.clear()
        node[None] = True


def protected_branch(node, components):
    for component in components:
        if node is None or None in node:
            break
        node = node.get(component)
    return node


# The caller may fall back only before it sends go. Until then this helper
# cannot modify the filesystem.
send('ready')
if sys.stdin.readline().strip() != 'go':
    sys.exit(0)
stop = threading.Event()
answers = queue.Queue()


def control():
    try:
        for line in sys.stdin:
            line = line.strip()
            if line == 'cancel':
                stop.set()
                answers.put(False)
                return
            if line == 'continue':
                answers.put(True)
    finally:
        stop.set()
        answers.put(False)


threading.Thread(target=control, daemon=True).start()
flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
files = 0
size = 0
last = 0.0


class Cancelled(Exception):
    pass


def check():
    if stop.is_set():
        raise Cancelled()


def identity(info):
    return info.st_dev, info.st_ino, stat.S_IFMT(info.st_mode)


def verify(chain):
    check()
    for parent, name, expected in chain:
        if identity(os.stat(name, dir_fd=parent, follow_symlinks=False)) != expected:
            raise OSError('Directory changed during deletion')


def progress(relative, force=False):
    global last
    now = time.monotonic()
    if force or now - last >= .04:
        last = now
        send('progress', relative=relative, files=files, bytes=size)


def error(relative, exc, more=False):
    progress(relative, True)
    send('error', relative=relative, message=str(exc), more=more)
    while True:
        check()
        try:
            if answers.get(timeout=.05):
                return 'failed'
            raise Cancelled()
        except queue.Empty:
            pass


def mount_id(fd):
    try:
        with open('/proc/self/fdinfo/%d' % fd, 'r', encoding='ascii') as info:
            for line in info:
                if line.startswith('mnt_id:'):
                    return int(line.split(':', 1)[1])
    except (OSError, ValueError):
        pass
    return None


def remove(parent, name, protected, relative, chain, depth, more=False):
    global files, size
    check()
    if protected is not None and None in protected:
        return 'skipped'
    if depth > 256:
        return error(relative, OSError('Directory nesting exceeds 256'), more)
    try:
        verify(chain)
        try:
            original = os.stat(name, dir_fd=parent, follow_symlinks=False)
        except FileNotFoundError:
            return 'deleted'
        ident = identity(original)
        if stat.S_ISDIR(original.st_mode):
            child = os.open(name, flags, dir_fd=parent)
            try:
                if identity(os.fstat(child)) != ident:
                    raise OSError('Directory changed during deletion')
                # A selected tree must not cross an embedded mount (including
                # same-device bind mounts). A path BELOW a mount is allowed.
                parent_mount, child_mount = mount_id(parent), mount_id(child)
                if original.st_dev != os.fstat(parent).st_dev or (parent_mount is not None and child_mount is not None and parent_mount != child_mount):
                    raise OSError('Mounted directory is not traversed during deletion')
                child_chain = chain + [(parent, name, ident)]
                verify(child_chain)
                kept = None
                entries = os.listdir(child)
                for index, entry in enumerate(entries):
                    check()
                    branch = protected.get(entry) if protected is not None else None
                    state = remove(child, entry, branch, relative + [entry], child_chain, depth + 1, more or index + 1 < len(entries))
                    if state != 'deleted' and kept != 'failed':
                        kept = state
                if kept:
                    return kept
                verify(child_chain)
                os.rmdir(name, dir_fd=parent)
            finally:
                os.close(child)
        else:
            # unlink acts on the directory entry, not on a symlink's target.
            verify(chain)
            if identity(os.stat(name, dir_fd=parent, follow_symlinks=False)) != ident:
                raise OSError('File changed during deletion')
            os.unlink(name, dir_fd=parent)
            if stat.S_ISREG(original.st_mode):
                size += original.st_size
        files += 1
        progress(relative)
        return 'deleted'
    except Cancelled:
        raise
    except OSError as exc:
        return error(relative, exc, more)


fds = []
try:
    parent = os.open('/', flags)
    fds.append(parent)
    chain = []
    # Every ancestor is opened without following symlinks; the directory
    # identities are revalidated before each deletion using local Linux calls.
    for component in parts[:-1]:
        verify(chain)
        fd = os.open(component, flags, dir_fd=parent)
        fds.append(fd)
        chain.append((parent, component, identity(os.fstat(fd))))
        verify(chain)
        parent = fd
    outcome = remove(parent, parts[-1], protected_branch(protected_root, parts), [], chain, 0)
except Cancelled:
    outcome = 'cancelled'
except OSError as exc:
    try:
        outcome = error([], exc)
    except Cancelled:
        outcome = 'cancelled'
finally:
    for fd in reversed(fds):
        os.close(fd)
progress([], True)
send('done', state=outcome, files=files, bytes=size)
# The control reader may still be blocked on stdin. All filesystem work and
# descriptor cleanup are finished; avoid interpreter shutdown lock races.
os._exit(0)
