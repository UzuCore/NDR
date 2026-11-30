"""Optional distro-native Trash provider. JSON stdin, bounded reply."""
import json
import os
import subprocess
import sys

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
