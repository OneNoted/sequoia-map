import os
import signal
import socket
import subprocess
import threading
import time
from concurrent.futures import ThreadPoolExecutor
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


def after(method, hit, matches=lambda *args: True):
    original = getattr(deploy, method)

    def wrapper(*args, **kwargs):
        result = original(*args, **kwargs)
        if matches(*args):
            setattr(deploy, method, original)
            hit()
        return result

    setattr(deploy, method, wrapper)


def inject(kind, step, mode):
    def hit():
        print("injected", kind, step, mode, time.monotonic(), flush=True)
        if mode in ("router", "both"):
            deploy.docker("kill", deploy.router)
            if mode == "router":
                deploy.docker("start", deploy.router)
                deploy.idle()
        if mode in ("kill", "both"):
            os.kill(os.getpid(), signal.SIGKILL)
        if mode == "fail":
            raise RuntimeError(f"injected {step}")

    if step == "pending":
        after("write", hit, lambda path, _: path.name == "pending")
    elif step == "create":
        after("run", hit, lambda *args: "compose" in args and "run" in args)
    elif step == "restart-policy":
        after("docker", hit, lambda action, *_: action == "update")
    elif step == "ready":
        after("start", hit)
    elif step == "route":
        after("admin", hit, lambda path: path.startswith("swap?"))
    elif step == "healthy":
        after("switch", hit)
    elif step == "commit":
        after("save", hit, lambda path, _: path == "current.json")
    elif step == "remove":
        after("docker", hit, lambda action, *_: action == "rm")
    elif step in ("clients", "activate", "check", "cleanup"):
        after(step, hit)
    else:
        original = deploy.switch

        def switch(service, name):
            assert service == kind
            deploy.switch = original
            path = Path("state") / kind
            if step == "record" and kind == "edge":
                if mode != "fail":

                    def recorded():
                        deadline = time.monotonic() + 40
                        while time.monotonic() < deadline:
                            if deploy.active(kind) == name:
                                return hit()
                            time.sleep(0.001)
                        raise AssertionError("active name did not change")

                    with ThreadPoolExecutor(max_workers=1) as pool:
                        watcher = pool.submit(recorded)
                        try:
                            return original(kind, name)
                        finally:
                            watcher.result()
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
                if step == "record" and verb == "start" and mode != "fail":
                    bypass.replace(path)
                    hit()
                    return
                if step == "cancel" and verb == "cancel":
                    bypass.replace(path)
                    hit()
                    time.sleep(0.75)
                    return
                with socket.socket(socket.AF_UNIX) as upstream:
                    upstream.settimeout(5)
                    upstream.connect(str(bypass))
                    upstream.sendall(payload)
                    upstream.shutdown(socket.SHUT_WR)
                    reply = upstream.makefile("rb").read()
                if verb == "take" and reply.startswith(b"ok\n"):
                    if step == "record" and mode == "fail":
                        path.with_suffix(".ready").unlink()
                        connection.sendall(reply)
                        try:
                            hit()
                        except RuntimeError:
                            return
                    if step == "cancel":
                        continue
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
                    if mode in ("undo", "rename"):
                        connection.sendall(reply)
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


UNDO = (
    "idle",
    "stage-server",
    "freeze-server",
    "stage-ingest",
    "freeze-ingest",
    "legacy-server",
    "legacy-ingest",
    "start",
    "migration",
    "territories",
    "health",
    "page",
    "state",
    "route",
)


def undo(step, mode):
    def fail():
        if mode == "kill":
            assert Path("timer").exists()
            print("killed", step, flush=True)
            os.kill(os.getpid(), signal.SIGKILL)
        raise RuntimeError(f"injected {step}")

    if step == "idle":
        after("idle", fail, lambda: True)
    elif step.startswith("stage-"):
        after(
            "write",
            fail,
            lambda path, _: path.name == "staging" and path.parent.name == step[6:],
        )
    elif step.startswith("freeze-"):
        after("freeze", fail, lambda kind, *_: kind == step[7:])
    elif step.startswith("legacy-"):
        after(
            "command",
            fail,
            lambda kind, _, action: action == "legacy" and kind == step[7:],
        )
    elif step == "start":
        after("docker", fail, lambda action, *_: action == "start")
    elif step == "migration" and mode == "kill":

        def exited():
            name = deploy.config["legacy"]["server"]
            deadline = time.monotonic() + 8
            while deploy.docker("inspect", "-f", "{{.State.ExitCode}}", name) == "0":
                assert time.monotonic() < deadline
                time.sleep(0.1)
            fail()

        after("docker", exited, lambda action, *_: action == "start")
    elif step in ("health", "territories", "page"):
        suffix = {
            "health": "/iris/health",
            "territories": "/api/territories",
            "page": "/",
        }[step]
        after("ready", fail, lambda url, *_: url.endswith(suffix))
    elif step == "state":
        after("sync_directory", fail, lambda path: path == deploy.ROOT)
    elif step == "route":
        unlink = Path.unlink

        def remove(path, *args, **kwargs):
            if path.name == "map-live.yaml":
                fail()
            return unlink(path, *args, **kwargs)

        Path.unlink = remove


ADOPTION = (
    "mark",
    "unstage-server",
    "unstage-ingest",
    "start-server",
    "start-ingest",
    "activate",
    "check",
    "save",
)


def adoption(step):
    undo("route", "fail")

    def fail(*args):
        raise RuntimeError(f"injected adoption {step}")

    def arm():
        if step.startswith("unstage-"):
            after("sync_directory", fail, lambda path: path.name == step[8:])
        elif step.startswith("start-"):
            after(
                "command",
                fail,
                lambda kind, _, action: action == "start" and kind == step[6:],
            )
        elif step in ("mark", "save"):
            save = deploy.save

            def interrupt(path, state):
                if path == "current.json" and bool(state.get("adopting")) == (
                    step == "mark"
                ):
                    fail()
                save(path, state)

            deploy.save = interrupt
        else:
            setattr(deploy, step, fail)

    after("stop_legacy", arm)
