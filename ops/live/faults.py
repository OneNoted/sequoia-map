import os
import signal
import socket
import subprocess
import threading
import time
from pathlib import Path

import deploy


def steps(kind, cold):
    yield "pending"
    if kind == "server" and not cold:
        yield "clients"
    yield from ("create", "restart-policy", "ready")
    if kind != "edge":
        yield "ping"
        if not cold:
            yield from ("freeze", "load")
            if kind == "server":
                yield "drain"
        yield "take"
    yield "record"
    if kind != "edge":
        yield from ("start", "status")
    yield from ("route", "healthy")
    if cold:
        yield "commit"
    if cold or kind == "server":
        yield "activate"
    yield "check"
    if not cold:
        yield "commit"
    yield from ("remove", "cleanup")


def inject(kind, step, mode):
    def hit():
        print("injected", kind, step, mode, flush=True)
        if mode == "kill":
            os.kill(os.getpid(), signal.SIGKILL)
        if mode == "fail":
            raise RuntimeError(f"injected {step}")

    def after(method, matches=lambda *args: True):
        original = getattr(deploy, method)

        def wrapper(*args, **kwargs):
            result = original(*args, **kwargs)
            if matches(*args):
                setattr(deploy, method, original)
                hit()
            return result

        setattr(deploy, method, wrapper)

    if step == "pending":
        after("write", lambda path, _: path.name == "pending")
    elif step == "create":
        after("run", lambda *args: "compose" in args and "run" in args)
    elif step == "restart-policy":
        after("docker", lambda action, *_: action == "update")
    elif step == "ready":
        after("start")
    elif step == "route":
        after("admin", lambda path: path.startswith("swap?"))
    elif step == "healthy":
        after("switch")
    elif step == "commit":
        after("save", lambda path, _: path == "current.json")
    elif step == "remove":
        after("docker", lambda action, *_: action == "rm")
    elif step in ("clients", "activate", "check", "cleanup"):
        after(step)
    else:
        original = deploy.switch

        def switch(service, name):
            assert service == kind
            deploy.switch = original
            path = Path("state") / kind
            if step == "record":
                if mode == "kill":

                    def recorded():
                        deadline = time.monotonic() + 40
                        while time.monotonic() < deadline:
                            if deploy.active(kind) == name:
                                hit()
                            time.sleep(0.001)

                    watcher = threading.Thread(target=recorded, daemon=True)
                    watcher.start()
                    original(kind, name)
                    watcher.join(timeout=1)
                    raise AssertionError("active name did not change")
                obstacle = path / "active.new"
                obstacle.mkdir()
                try:
                    original(kind, name)
                except subprocess.CalledProcessError:
                    hit()
                finally:
                    obstacle.rmdir()
                raise AssertionError("unexpected record success")
            target = deploy.active(kind) if step in ("freeze", "drain") else name
            intercept(
                path / (target + ".sock"), step, mode, hit, lambda: original(kind, name)
            )

        deploy.switch = switch


def intercept(path, step, mode, hit, switch):
    bypass = path.with_suffix(".relay")
    path.rename(bypass)
    listener = socket.socket(socket.AF_UNIX)
    listener.bind(str(path))
    listener.listen()
    listener.settimeout(0.1)
    finished = threading.Event()

    def relay():
        while not finished.is_set():
            try:
                connection, _ = listener.accept()
            except TimeoutError:
                continue
            with connection:
                payload = connection.makefile("rb").read()
                verb = payload.split(b"\n", 1)[0].decode()
                with socket.socket(socket.AF_UNIX) as upstream:
                    upstream.settimeout(5)
                    upstream.connect(str(bypass))
                    upstream.sendall(payload)
                    upstream.shutdown(socket.SHUT_WR)
                    reply = upstream.makefile("rb").read()
                if verb == step and reply.startswith(b"ok\n"):
                    bypass.replace(path)
                    if mode == "kill":
                        connection.sendall(reply)
                    try:
                        hit()
                    except RuntimeError:
                        return
                    if mode == "timeout":
                        time.sleep(3.75)
                    return
                connection.sendall(reply)

    thread = threading.Thread(target=relay)
    thread.start()
    try:
        switch()
    finally:
        finished.set()
        thread.join()
        listener.close()
        if bypass.exists():
            bypass.replace(path)
