"""Optional distro-native Trash provider. JSON stdin, bounded reply."""
import json
import os
import subprocess
import sys


# GIO's C API is the same provider used by the gio executable. Reuse it
# for the life of the helper instead of starting another process for
# every item. No Python GI package or additional installation is needed.
# Fall back to the CLI only when the library cannot be initialized,
# never after a trash operation has started.
class NativeGio:
    def __init__(self):
        import ctypes as C
        import threading
        self.C = C
        self.threading = threading
        self.gio = C.CDLL("libgio-2.0.so.0")
        self.obj = C.CDLL("libgobject-2.0.so.0")
        self.glib = C.CDLL("libglib-2.0.so.0")
        class Error(C.Structure):
            _fields_ = [("domain", C.c_uint32), ("code", C.c_int), ("message", C.c_char_p)]
        self.Error = C.POINTER(Error)
        def bind(lib, name, result, *args):
            f = getattr(lib, name)
            f.restype = result
            f.argtypes = args
            return f
        ptr = C.c_void_p
        self.file = bind(self.gio, "g_file_new_for_path", ptr, C.c_char_p)
        self.query = bind(self.gio, "g_file_query_info", ptr, ptr, C.c_char_p, C.c_int, ptr, C.POINTER(self.Error))
        self.get_bool = bind(self.gio, "g_file_info_get_attribute_boolean", C.c_int, ptr, C.c_char_p)
        self.move = bind(self.gio, "g_file_trash", C.c_int, ptr, ptr, C.POINTER(self.Error))
        self.new_cancel = bind(self.gio, "g_cancellable_new", ptr)
        self.cancel = bind(self.gio, "g_cancellable_cancel", None, ptr)
        self.unref = bind(self.obj, "g_object_unref", None, ptr)
        self.free_error = bind(self.glib, "g_error_free", None, self.Error)

    def request(self, mode, paths):
        token = self.new_cancel()
        if not token:
            raise OSError("Unable to initialize GIO cancellation")
        expired = self.threading.Event()
        def expire():
            expired.set()
            self.cancel(token)
        timer = self.threading.Timer(8 if mode == "probe" else 25, expire)
        timer.daemon = True
        try:
            timer.start()
        except BaseException:
            self.unref(token)
            raise
        try:
            for path in paths:
                if expired.is_set():
                    return {"ok": False, "error": "GIO request timed out", "backend": "native"}
                item = self.file(os.fsencode(path))
                if not item:
                    raise OSError("Unable to initialize GIO file")
                error = self.Error()
                try:
                    if mode == "probe":
                        info = self.query(item, b"access::can-trash", 0, token, self.C.byref(error))
                        if info:
                            try:
                                ok = bool(self.get_bool(info, b"access::can-trash"))
                            finally:
                                self.unref(info)
                        else:
                            ok = False
                    else:
                        ok = bool(self.move(item, token, self.C.byref(error)))
                    if not ok:
                        detail = error.contents.message.decode("utf-8", "replace") if error and error.contents.message else "Trash is unavailable"
                        return {"ok": False, "error": detail[:1000], "backend": "native"}
                finally:
                    if error:
                        self.free_error(error)
                    self.unref(item)
            return {"ok": True, "backend": "native"}
        finally:
            # Join before releasing the native cancellation object. The
            # timer may be inside g_cancellable_cancel on another thread.
            timer.cancel()
            timer.join()
            self.unref(token)

def native_provider():
    try:
        return NativeGio()
    except (ImportError, OSError, AttributeError):
        return None

NATIVE = native_provider()

def main(request):
    mode = request["mode"]
    items = request["items"]
    if not 1 <= len(items) <= 256 or (mode == "trash" and len(items) != 1):
        raise ValueError("Invalid trash selection")
    paths = []
    for parts in items:
        if not parts or any(not isinstance(x,str) or not x or x in (".","..") or "/" in x or any(ord(c)<32 for c in x) for x in parts):
            raise ValueError("Invalid trash path")
        paths.append("/" + "/".join(parts))
    if mode not in ("probe", "trash"):
        raise ValueError("Invalid trash mode")
    if NATIVE is not None:
        print(json.dumps(NATIVE.request(mode, paths)))
        return
    env = dict(os.environ, LC_ALL="C")
    # gio trash never falls back to permanent deletion. Do not add --force.
    if mode == "probe":
        r = subprocess.run(["/usr/bin/gio","info","-a","access::can-trash","--",*paths],
                           env=env,capture_output=True,timeout=8)
        print(json.dumps({"ok":r.returncode == 0 and
            sum(line.strip()==b"access::can-trash: TRUE" for line in r.stdout.splitlines()) == len(paths)}))
    elif mode == "trash":
        r = subprocess.run(["/usr/bin/gio","trash","--",paths[0]],env=env,capture_output=True,timeout=25)
        print(json.dumps({"ok":r.returncode==0, "error":r.stderr.decode("utf-8","replace")[:1000]}))
    else:
        raise ValueError("Invalid trash mode")

# One session may process many selected files. Never read the next
# request until the current one has completed; the Rust caller can stop
# after any error or cancellation.
for line in sys.stdin:
    try:
        main(json.loads(line))
    except Exception as exc:
        print(json.dumps({"ok":False,"error":str(exc)[:1000]}))
    sys.stdout.flush()
