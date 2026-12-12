# Embedded WSL-local file processing; paths arrive as JSON components, never
# executable text. No elevation. New copies use private stages and an atomic
# no-replace commit. Existing destination conflicts stay in the Windows UI.
import ctypes
import errno
import json
import os
import secrets
import stat
import sys
import threading
import time


def send(event, **values):
    print(json.dumps(dict(event=event, **values), ensure_ascii=True), flush=True)


class Decline(Exception):
    pass


class Cancelled(Exception):
    pass


flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
fileflags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
stop = threading.Event()
authorized = threading.Event()
files = folders = size = 0
last = 0.0
preflight_at = 0.0
prepared_entries = 0
prepared_files = prepared_bytes = 0
compat_required = None
fds = []
# A bounded table of inode identities; extra links live only in our stage.
MAX_LINKED_INODES = 16384
prepared_links = set()
anchors = {}


def valid(parts):
    return isinstance(parts, list) and bool(parts) and all(
        isinstance(p, str) and p not in ('', '.', '..') and '/' not in p and '\x00' not in p
        for p in parts)


def ident(info):
    return info.st_dev, info.st_ino, stat.S_IFMT(info.st_mode)


def signature(info):
    return ident(info), info.st_size, info.st_mtime_ns, info.st_ctime_ns, info.st_mode


def check():
    if stop.is_set():
        raise Cancelled()


def verify(chain):
    check()
    for parent, name, expected in chain:
        if ident(os.stat(name, dir_fd=parent, follow_symlinks=False)) != expected:
            raise OSError('Directory identity changed')


def mount_id(fd):
    # fdinfo is an ASCII kernel interface. Keep it in bytes; no text
    # decoder is needed for the mount ID of each visited directory.
    with open('/proc/self/fdinfo/%d' % fd, 'rb') as info:
        for line in info:
            if line.startswith(b'mnt_id:'):
                return int(line.split(b':', 1)[1])
    raise Decline('No mount identity')


def local_mount(fd):
    mount = mount_id(fd)
    with open('/proc/self/mountinfo', 'r', encoding='utf-8', errors='replace') as info:
        for line in info:
            if line.split(' ', 1)[0] == str(mount):
                if line.split(' - ', 1)[1].split(' ', 1)[0] in ('ext4', 'ext3', 'ext2', 'btrfs', 'xfs', 'f2fs'):
                    return mount
                break
    raise Decline('Not a local Linux filesystem')


def parent_of(parts):
    parent = os.open('/', flags)
    fds.append(parent)
    chain = []
    for part in parts[:-1]:
        verify(chain)
        fd = os.open(part, flags, dir_fd=parent)
        fds.append(fd)
        chain.append((parent, part, ident(os.fstat(fd))))
        verify(chain)
        parent = fd
    return parent, parts[-1], chain


def open_dir(parent, name, info, mount):
    fd = os.open(name, flags, dir_fd=parent)
    try:
        if ident(os.fstat(fd)) != ident(info):
            raise OSError('Directory changed')
        if mount_id(fd) != mount:
            raise OSError('Embedded mount point is not traversed')
        return fd
    except BaseException:
        os.close(fd)
        raise


def regular_metadata(fd, info):
    if info.st_mode & 0o7000:
        raise Decline('Special Unix mode requires compatibility path')
    if os.listxattr(fd):
        raise Decline('Extended metadata requires compatibility path')


def inspect(parent, name, chain, mount, depth, descriptions, listed=None):
    # Read-only preflight: reject special/reparse entries, cross-mount trees,
    # and metadata that the new fast path does not promise to reproduce.
    global compat_required, prepared_entries, preflight_at, prepared_files, prepared_bytes
    check()
    prepared_entries += 1
    now = time.monotonic()
    if now - preflight_at >= .25:
        preflight_at = now
        send('preparing', entries=prepared_entries)
    if depth > 256:
        raise OSError('Directory nesting exceeds 256')
    # Directory entries come from the already-open, identity-checked
    # directory descriptor. Only the read-only preflight may reuse their
    # stat data. Every file is still opened no-follow and signature checked,
    # and the directory ancestry is rechecked after enumeration.
    info = listed
    if info is None:
        verify(chain)
        info = os.stat(name, dir_fd=parent, follow_symlinks=False)
    if stat.S_ISDIR(info.st_mode):
        if listed is not None:
            verify(chain)
        fd = open_dir(parent, name, info, mount)
        try:
            try:
                regular_metadata(fd, info)
            except Decline as exc:
                compat_required = str(exc)
            inside = chain + [(parent, name, ident(info))]
            with os.scandir(fd) as children:
                for entry in children:
                    child = entry.name
                    if descriptions and child.lower() in ('descript.dat', 'descript.ion'):
                        compat_required = 'NDR description metadata requires compatibility path'
                    check()
                    inspect(fd, child, inside, mount, depth + 1, descriptions,
                            entry.stat(follow_symlinks=False))
            verify(inside)
            if signature(os.fstat(fd)) != signature(info):
                raise OSError('Source directory changed during preparation')
        finally:
            os.close(fd)
    elif stat.S_ISREG(info.st_mode):
        prepared_files += 1
        prepared_bytes += info.st_size
        if info.st_nlink > 1:
            prepared_links.add(ident(info))
            if len(prepared_links) > MAX_LINKED_INODES:
                raise OSError('Hard-link identity budget exceeded')
        fd = os.open(name, fileflags, dir_fd=parent)
        try:
            if signature(os.fstat(fd)) != signature(info):
                raise OSError('Source file changed during preparation')
            try:
                regular_metadata(fd, info)
            except Decline as exc:
                compat_required = str(exc)
        finally:
            os.close(fd)
    else:
        raise OSError('Only ordinary files and directories can be copied')


def control():
    try:
        for line in sys.stdin:
            command = line.strip()
            if command == 'go':
                authorized.set()
            elif command == 'cancel':
                break
    finally:
        stop.set()
        authorized.set()


def progress(relative, force=False):
    global last
    now = time.monotonic()
    if force or now - last >= .04:
        last = now
        send('progress', relative=relative, files=files, bytes=size)


def metadata(fd, info):
    # Only basic modes/times were admitted by preflight. Re-check the live
    # source before publishing; never elevate or copy setuid/capabilities.
    os.fchmod(fd, stat.S_IMODE(info.st_mode))
    os.utime(fd, ns=(info.st_atime_ns, info.st_mtime_ns))


def copy_entry(parent, name, target, outname, chain, mount, relative, depth, descriptions):
    global files, folders, size
    if depth > 256:
        raise OSError('Directory nesting exceeds 256')
    verify(chain)
    info = os.stat(name, dir_fd=parent, follow_symlinks=False)
    if stat.S_ISDIR(info.st_mode):
        fd = open_dir(parent, name, info, mount)
        try:
            regular_metadata(fd, info)
            os.mkdir(outname, 0o700, dir_fd=target)
            dst = os.open(outname, flags, dir_fd=target)
            try:
                inside = chain + [(parent, name, ident(info))]
                with os.scandir(fd) as children:
                    for entry in children:
                        child = entry.name
                        check()
                        if descriptions and child.lower() in ('descript.dat', 'descript.ion'):
                            raise OSError('Description metadata appeared during copy')
                        copy_entry(fd, child, dst, child, inside, mount, relative + [child], depth + 1, descriptions)
                verify(inside)
                if signature(os.fstat(fd)) != signature(info):
                    raise OSError('Source directory changed during copy')
                regular_metadata(fd, info)
                metadata(dst, info)
                folders += 1
            finally:
                os.close(dst)
        finally:
            os.close(fd)
    elif stat.S_ISREG(info.st_mode):
        src = os.open(name, fileflags, dir_fd=parent)
        try:
            if signature(os.fstat(src)) != signature(info):
                raise OSError('Source file changed before copy')
            regular_metadata(src, info)
            key = ident(info)
            previous = anchors.get(key)
            if previous is not None:
                before, anchor, identity = previous
                verify(chain)
                if signature(info) != before or signature(os.fstat(src)) != before:
                    raise OSError('Hard-linked source changed during copy')
                if ident(os.stat(anchor, dir_fd=stage_fd, follow_symlinks=False)) != identity:
                    raise OSError('Stage hard-link identity changed')
                os.link(anchor, outname, src_dir_fd=stage_fd, dst_dir_fd=target, follow_symlinks=False)
                if ident(os.stat(outname, dir_fd=target, follow_symlinks=False)) != identity:
                    raise OSError('New hard-link identity mismatch')
                files += 1
                size += info.st_size
                progress(relative)
                return
            dst = os.open(outname, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600, dir_fd=target)
            try:
                remaining = info.st_size
                kernel_copy = hasattr(os, 'copy_file_range')
                while remaining:
                    check()
                    want = min(remaining, 1024 * 1024)
                    if kernel_copy:
                        try:
                            n = os.copy_file_range(src, dst, want)
                        except OSError as exc:
                            if exc.errno not in (errno.EXDEV, errno.ENOSYS, errno.EINVAL, errno.EOPNOTSUPP):
                                raise
                            kernel_copy = False
                            continue
                    else:
                        data = os.read(src, want)
                        n = len(data)
                        view = memoryview(data)
                        while view:
                            written = os.write(dst, view)
                            view = view[written:]
                    if not n:
                        raise OSError('Source file truncated during copy')
                    remaining -= n
                    size += n
                    progress(relative)
                verify(chain)
                if signature(os.fstat(src)) != signature(info) or signature(os.stat(name, dir_fd=parent, follow_symlinks=False)) != signature(info):
                    raise OSError('Source file changed during copy')
                regular_metadata(src, info)
                if os.fstat(dst).st_size != info.st_size:
                    raise OSError('Staged size mismatch')
                metadata(dst, info)
                if info.st_nlink > 1:
                    if len(anchors) >= MAX_LINKED_INODES:
                        raise OSError('Hard-link identity budget exceeded')
                    anchor = 'link-%d' % len(anchors)
                    os.link(outname, anchor, src_dir_fd=target, dst_dir_fd=stage_fd, follow_symlinks=False)
                    identity = ident(os.fstat(dst))
                    if ident(os.stat(anchor, dir_fd=stage_fd, follow_symlinks=False)) != identity:
                        raise OSError('Stage hard-link identity mismatch')
                    anchors[key] = (signature(info), anchor, identity)
                files += 1
                progress(relative)
            finally:
                os.close(dst)
        finally:
            os.close(src)
    else:
        raise OSError('Source is not an ordinary file or directory')


def clear_stage(fd):
    # Only called on our own private stage. Restore temporary directory
    # permissions for cleanup; never traverse a link or a mounted subtree.
    os.fchmod(fd, 0o700)
    mount = mount_id(fd)
    for name in os.listdir(fd):
        info = os.stat(name, dir_fd=fd, follow_symlinks=False)
        if stat.S_ISDIR(info.st_mode):
            child = open_dir(fd, name, info, mount)
            try:
                clear_stage(child)
            finally:
                os.close(child)
            if ident(os.stat(name, dir_fd=fd, follow_symlinks=False)) != ident(info):
                raise OSError('Stage identity changed')
            os.rmdir(name, dir_fd=fd)
        else:
            os.unlink(name, dir_fd=fd)


def count_entry(parent, name, chain, mount, depth, listed=None):
    global files, folders, size
    if depth > 256:
        raise OSError('Directory nesting exceeds 256')
    verify(chain)
    # The caller's no-follow DirEntry stat came from this same opened
    # directory. Retain the full ancestry check, no-follow open, mount
    # check and final signature check rather than repeating that stat.
    info = listed if listed is not None else os.stat(name, dir_fd=parent, follow_symlinks=False)
    if stat.S_ISDIR(info.st_mode):
        fd = open_dir(parent, name, info, mount)
        try:
            inside = chain + [(parent, name, ident(info))]
            # This read-only walk owns the opened directory fd. Its
            # identity and ancestry are checked before descending and
            # after enumeration. Ordinary leaves need no repeated full
            # ancestor traversal; no cached result authorizes a mutation.
            with os.scandir(fd) as children:
                for child in children:
                    check()
                    child_info = child.stat(follow_symlinks=False)
                    if stat.S_ISDIR(child_info.st_mode):
                        count_entry(fd, child.name, inside, mount, depth + 1, child_info)
                    elif stat.S_ISREG(child_info.st_mode):
                        if depth + 1 > 256:
                            raise OSError('Directory nesting exceeds 256')
                        files += 1
                        size += child_info.st_size
                    elif depth + 1 > 256:
                        raise OSError('Directory nesting exceeds 256')
            verify(inside)
            if signature(os.fstat(fd)) != signature(info):
                raise OSError('Directory changed during folder-size scan')
            folders += 1
        finally:
            os.close(fd)
    elif stat.S_ISREG(info.st_mode):
        files += 1
        size += info.st_size
    # Symlinks and special Linux entries are not ordinary file data.


def noreplace(srcfd, src, dstfd, dst):
    if renameat2(srcfd, os.fsencode(src), dstfd, os.fsencode(dst), 1) != 0:
        number = ctypes.get_errno()
        raise OSError(number, os.strerror(number))


started = False
stage = None
stage_fd = None
stage_identity = None
committed = False
try:
    request = json.loads(sys.stdin.readline())
    mode = request['mode']
    parts = request['parts']
    if mode not in ('copy', 'move', 'size') or not valid(parts):
        raise ValueError('Invalid WSL file operation')
    # Start the cancellation reader before the read-only preflight, not only
    # after authorization. EOF/cancel must stop even a very large scan.
    threading.Thread(target=control, daemon=True).start()
    parent, name, chain = parent_of(parts)
    mount = local_mount(parent)
    source = os.stat(name, dir_fd=parent, follow_symlinks=False)
    if not stat.S_ISDIR(source.st_mode) and not stat.S_ISREG(source.st_mode):
        raise OSError('Only ordinary files and directories are supported')
    if stat.S_ISDIR(source.st_mode):
        fd = open_dir(parent, name, source, mount)
        os.close(fd)
    if mode != 'size':
        destination = request['destination']
        if not valid(destination):
            raise ValueError('Invalid WSL destination')
        destparent, destname, destchain = parent_of(destination)
        if local_mount(destparent) != mount:
            raise Decline('Different filesystem or mount')
        if ident(source) == ident(os.fstat(destparent)) or any(ident(source) == a[2] for a in destchain):
            raise OSError('Destination is inside the source directory')
        try:
            os.stat(destname, dir_fd=destparent, follow_symlinks=False)
            raise FileExistsError('Destination already exists')
        except FileNotFoundError:
            pass
        libc = ctypes.CDLL(None, use_errno=True)
        renameat2 = getattr(libc, 'renameat2', None)
        if renameat2 is None:
            raise Decline('Atomic no-replace rename unavailable')
        renameat2.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint]
        renameat2.restype = ctypes.c_int
        if mode == 'copy':
            inspect(parent, name, chain, mount, 0, request['descriptions'])
            if compat_required:
                raise Decline(compat_required)
    if mode == 'copy':
        send('ready', files=prepared_files, bytes=prepared_bytes)
    elif mode == 'move':
        send('ready', files=1)
    else:
        send('ready')
    authorized.wait()
    check()
    started = True
    verify(chain)
    if signature(os.stat(name, dir_fd=parent, follow_symlinks=False)) != signature(source):
        raise OSError('Source changed before operation')
    if mode == 'size':
        count_entry(parent, name, chain, mount, 0)
        check()
        state = 'scanned'
    elif mode == 'move':
        verify(destchain)
        check()
        noreplace(parent, name, destparent, destname)
        committed = True
        files = 1
        state = 'moved'
    else:
        verify(destchain)
        stage = '.ndr-wsl-copy-' + secrets.token_hex(16)
        os.mkdir(stage, 0o700, dir_fd=destparent)
        stage_identity = ident(os.stat(stage, dir_fd=destparent, follow_symlinks=False))
        stage_fd = os.open(stage, flags, dir_fd=destparent)
        if ident(os.fstat(stage_fd)) != stage_identity:
            os.close(stage_fd)
            stage_fd = None
            raise OSError('New stage identity changed')
        copy_entry(parent, name, stage_fd, 'payload', chain, mount, [], 0, request['descriptions'])
        # Drop each private anchor before publishing. The copied payload owns
        # all remaining links, including only those actually in the selection.
        for _, anchor, identity in anchors.values():
            check()
            if ident(os.stat(anchor, dir_fd=stage_fd, follow_symlinks=False)) != identity:
                raise OSError('Stage hard-link identity changed')
            os.unlink(anchor, dir_fd=stage_fd)
        check()
        verify(chain)
        verify(destchain)
        if ident(os.stat(stage, dir_fd=destparent, follow_symlinks=False)) != stage_identity:
            raise OSError('Stage identity changed')
        noreplace(stage_fd, 'payload', destparent, destname)
        committed = True
        state = 'copied'
    terminal = ('done', dict(state=state, files=files, bytes=size, folders=folders))
except Cancelled:
    terminal = ('done', dict(state='cancelled', files=0, bytes=0, folders=0))
except Decline as exc:
    terminal = ('refused' if started else 'declined', dict(message=str(exc)))
except Exception as exc:
    terminal = ('done', dict(state='copied' if mode == 'copy' else 'moved', files=files, bytes=size, folders=folders)) if committed else ('refused', dict(message=str(exc)))
finally:
    if stage_fd is not None:
        try:
            if ident(os.stat(stage, dir_fd=destparent, follow_symlinks=False)) != stage_identity:
                raise OSError('Stage identity changed')
            if not committed:
                clear_stage(stage_fd)
            os.rmdir(stage, dir_fd=destparent)
        except Exception as exc:
            if committed:
                terminal[1]['warning'] = 'Copy committed; stage cleanup failed: ' + str(exc)
            else:
                terminal = ('refused', dict(message='Stage cleanup failed: ' + str(exc)))
        os.close(stage_fd)
    for fd in reversed(fds):
        os.close(fd)
if 'terminal' in globals():
    send(terminal[0], **terminal[1])
# All file work is done. Avoid interpreter shutdown races with stdin thread.
os._exit(0)
