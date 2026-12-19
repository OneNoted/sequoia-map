#!/usr/bin/env python3
import fcntl
import hashlib
import http.client
import ipaddress
import json
import os
import re
import socket
import subprocess
import sys
import time
import urllib.request
import uuid
from pathlib import Path

ROOT = Path.cwd()
STATE = ROOT / "state"
REPO = "OneNoted/sequoia-map"
IMAGES = "ghcr.io/onenoted/sequoia-map-"
LIVE = IMAGES + "server:live"
KINDS = ("server", "ingest", "edge")
STORE = "client-releases"
HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def run(*args):
    return subprocess.check_output(args, text=True, timeout=120).strip()


def docker(*args):
    return run("docker", *args)


def sync_directory(path):
    fd = os.open(path, os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def write(path, data):
    tmp = path.with_suffix(".tmp")
    with tmp.open("w") as file:
        file.write(data)
        file.flush()
        os.fsync(file.fileno())
    tmp.replace(path)
    sync_directory(path.parent)


def save(path, data):
    write(ROOT / path, json.dumps(data))


def read(path, default=None):
    return json.loads(path.read_text()) if path.exists() else default


def active(kind):
    return (STATE / kind / "active").read_text()


def endpoint(name, port):
    ip = docker(
        "inspect",
        "-f",
        "{{(index .NetworkSettings.Networks " + json.dumps(network) + ").IPAddress}}",
        name,
    )
    try:
        ip = ipaddress.IPv4Address(ip)
    except ValueError as error:
        raise RuntimeError(f"{name} has no address on {network}") from error
    return f"http://{ip}:{port}"


def ready(url, check=lambda body: True, timeout=60):
    deadline = time.monotonic() + timeout
    while True:
        try:
            with HTTP.open(url, timeout=3) as response:
                if check(response.read()):
                    return
        except (OSError, http.client.HTTPException):
            pass
        if time.monotonic() >= deadline:
            raise RuntimeError(f"not ready: {url}")
        time.sleep(0.2)


def pull(ref):
    refs = read(ROOT / "pulled.json", [])
    if ref not in refs:
        save("pulled.json", refs + [ref])
    if subprocess.run(
        ["docker", "image", "inspect", "-f", "{{.Id}}", ref],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=20,
        check=False,
    ).returncode:
        docker("pull", "-q", ref)


def verify(payload, bundle, commit):
    write(ROOT / "release.json", payload + "\n")
    write(ROOT / "bundle.json", bundle)
    run(
        ROOT / "gh",
        "attestation",
        "verify",
        "release.json",
        "--bundle",
        "bundle.json",
        "--repo",
        REPO,
        "--deny-self-hosted-runners",
        "--cert-identity",
        f"https://github.com/{REPO}/.github/workflows/deploy-images.yml@refs/heads/main",
        "--source-ref",
        "refs/heads/main",
        "--source-digest",
        commit,
    )


def published():
    labels = json.loads(
        docker(
            "buildx",
            "imagetools",
            "inspect",
            LIVE,
            "--format",
            "{{json .Image.Config.Labels}}",
        )
    )
    payload = labels["io.sequoia.release"]
    release = json.loads(payload)
    if not re.fullmatch("[0-9a-f]{40}", release["commit"]):
        raise ValueError("invalid release commit")
    verify(payload, labels["io.sequoia.bundle"], release["commit"])
    images = release["images"]
    if set(images) != set(KINDS) or any(
        not re.fullmatch(
            re.escape(IMAGES + kind) + "@sha256:[0-9a-f]{64}", images[kind]
        )
        for kind in KINDS
    ):
        raise ValueError("invalid release image")
    return release


def publication(release):
    return [release["run"], release["attempt"]]


def clients(release):
    image = release["images"]["server"]
    pull(image)
    staged = docker(
        "run",
        "--rm",
        "--network",
        "none",
        "-v",
        f"{project}_{STORE}:/srv/client-releases",
        "-e",
        "SEQUOIA_CLIENT_RELEASES=/srv/client-releases",
        image,
        "/app/sequoia-server",
        "client-release",
        "stage",
    )
    return json.loads(staged)["id"]


def client_command(name, *args):
    return json.loads(
        docker("exec", name, "/app/sequoia-server", "client-release", *args)
    )


def compose(release, kind, name):
    volume = {"server": STORE, "ingest": "ingest-data"}.get(kind)
    app = {
        "image": release["images"][kind],
        "container_name": name,
        "pull_policy": "never",
    }
    app["labels"] = {"io.sequoia.controller": prefix}
    override = {
        "services": {kind: app},
        "networks": {"default": {"external": True, "name": network}},
    }
    override["volumes"] = {
        key: {"external": True, "name": f"{project}_{key}"}
        for key in ("pgdata", "pgbackups", STORE, "ingest-data")
    }
    if volume:
        app["volumes"] = [f"{STATE / kind}:/run/map"]
        app["environment"] = {"MAP_INSTANCE": name}
        if kind == "ingest":
            app["environment"]["SEQUOIA_SERVER_URL"] = f"http://{router}:3000"
    else:
        app["environment"] = {
            "MAP_SERVER": f"{router}:3000",
            "MAP_INGEST": f"{router}:3010",
        }
    write(ROOT / "app.yaml", release["compose"])
    write(ROOT / "override.json", json.dumps(override))
    return [
        "docker",
        "compose",
        "--env-file",
        ".env",
        "-p",
        name,
        "-f",
        "app.yaml",
        "-f",
        "override.json",
    ]


def fingerprint(release, kind):
    args = compose(release, kind, "candidate")
    config = json.loads(run(*args, "config", "--format", "json"))["services"][kind]
    if kind == "server":
        config["image"] = release["api"]
    return hashlib.sha256(json.dumps(config, sort_keys=True).encode()).hexdigest()


def launch(release, kind, name):
    pull(release["images"][kind])
    run(
        *compose(release, kind, name),
        "run",
        "-d",
        "-T",
        "--no-deps",
        "--name",
        name,
        "--pull",
        "never",
        kind,
    )
    docker("update", "--restart", "unless-stopped", name)


def start(release, kind, name):
    launch(release, kind, name)
    url = endpoint(name, {"edge": 80, "server": 3000, "ingest": 3010}[kind])
    ready(url + ("/health" if kind == "ingest" else "/api/health"))
    if kind == "edge":
        ready(url + "/iris/health")
    if kind == "server":
        ready(url + "/", lambda body: b"<html" in body.lower())


def remove_unused(keep):
    names = docker(
        "ps",
        "-a",
        "--filter",
        f"label=io.sequoia.controller={prefix}",
        "--format",
        "{{.Names}}",
    ).splitlines()
    for name in set(names) - keep:
        docker("rm", "-f", "-v", name)
        for kind in KINDS:
            for suffix in ("sock", "ready"):
                (STATE / kind / f"{name}.{suffix}").unlink(missing_ok=True)


def cleanup():
    remove_unused(set(names().values()))
    state = read(ROOT / "current.json")
    refs = set(read(ROOT / "pulled.json", []))
    retain = set(state["release"]["images"].values())
    if state["previous"]:
        retain.update(state["previous"]["images"].values())
    for ref in refs - retain:
        if (
            subprocess.run(
                ["docker", "image", "rm", ref], timeout=30, check=False
            ).returncode
            == 0
        ):
            refs.remove(ref)
    save("pulled.json", sorted(refs))


def admin(path):
    return run(
        "curl",
        "--unix-socket",
        str(STATE / "admin.sock"),
        "--max-time",
        "40",
        "--fail-with-body",
        "-sS",
        "-X",
        "POST",
        f"http://localhost/{path}",
    )


def idle():
    deadline = time.monotonic() + 41
    while True:
        try:
            admin("idle")
            return
        except subprocess.CalledProcessError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(0.25)


def command(kind, name, action, body=b"", timeout=4):
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(timeout)
        conn.connect(str(STATE / kind / f"{name}.sock"))
        conn.sendall(action.encode() + b"\n" + body)
        conn.shutdown(socket.SHUT_WR)
        with conn.makefile("rb") as reader:
            answer = reader.readline()
            if not answer:
                raise ConnectionResetError(f"{name} disconnected during {action}")
            if answer in (b"busy\n", b"paused\n"):
                return False
            if answer != b"ok\n":
                raise RuntimeError(f"{name} refused {action}")
            reader.read()
            return True


def container_status(name):
    return docker("ps", "-a", "--filter", f"name=^/{name}$", "--format", "{{.State}}")


def stopped(name, missed_probe=False):
    deadline = time.monotonic() + 1
    while True:
        status = container_status(name)
        if not missed_probe or status != "running" or time.monotonic() >= deadline:
            return status in ("", "dead", "exited", "restarting")
        time.sleep(0.1)


def healthy(kind, name):
    try:
        url = endpoint(name, {"edge": 80, "server": 3000, "ingest": 3010}[kind])
        if kind == "edge":
            try:
                HTTP.open(url + "/metrics", timeout=2).close()
            except urllib.error.HTTPError as error:
                return error.code == 403
            return False
        with HTTP.open(
            url + ("/health" if kind == "ingest" else "/api/health"), timeout=2
        ):
            pass
        return command(kind, name, "status", timeout=2)
    except (
        OSError,
        http.client.HTTPException,
        RuntimeError,
        subprocess.SubprocessError,
    ):
        return False


def switch(kind, name):
    old = active(kind)
    cold = stopped(old, missed_probe=not healthy(kind, old))
    admin(f"swap?service={kind}&name={name}&cold={int(cold)}")
    if not healthy(kind, name):
        raise RuntimeError(f"{name} failed after switch")


def activate(staged):
    name = active("server")
    current = client_command(name, "status")["current"]
    if current != staged:
        client_command(name, "activate", staged, "--expect", current or "none")


def names():
    return {kind: active(kind) for kind in KINDS}


def candidate(kind):
    return f"{prefix}-{kind}-{uuid.uuid4().hex[:12]}"


def prepare(release):
    STATE.mkdir()
    hashes = {kind: fingerprint(release, kind) for kind in KINDS}
    staged = clients(release)
    for kind in KINDS:
        directory = STATE / kind
        directory.mkdir()
        os.chown(directory, 10001, 10001)
        directory.chmod(0o750)
        name = candidate(kind)
        write(directory / "active", name)
        (directory / "active").chmod(0o644)
        write(directory / "staging", "")
    docker(
        "run",
        "-d",
        "--restart",
        "unless-stopped",
        "--name",
        router,
        "--network",
        network,
        "--log-opt",
        "max-size=10m",
        "--log-opt",
        "max-file=3",
        "-v",
        f"{STATE}:/state",
        "-v",
        f"{ROOT / 'router'}:/router:ro",
        "--entrypoint",
        "/router",
        "postgres:18.3-alpine",
    )
    for kind in KINDS:
        start(release, kind, active(kind))
    seed()
    ready(
        endpoint(router, 8080) + "/api/territories", lambda data: bool(json.loads(data))
    )
    write(
        ROOT / "bootstrap.json", json.dumps(dict(release, hashes=hashes, staged=staged))
    )
    print("ready", endpoint(router, 8080))


def seed():
    with HTTP.open(
        endpoint(config["legacy"]["server"], 3000) + "/api/live/state", timeout=5
    ) as response:
        data = response.read()
    command("server", active("server"), "load", b"bootstrap\n" + data)


def initial_state():
    release = read(ROOT / "bootstrap.json")
    return {
        "release": release,
        "previous": None,
        "seen": publication(release),
        "names": names(),
    }


def resume():
    for kind in ("server", "ingest"):
        (STATE / kind / "staging").unlink(missing_ok=True)
        sync_directory(STATE / kind)
    for kind in ("server", "ingest"):
        command(kind, active(kind), "start")


def stop_legacy():
    legacy = config["legacy"]
    docker("stop", "-t", "2", legacy["edge"], legacy["ingest"])
    docker("stop", "-t", "1", legacy["server"])


def adopt():
    state = initial_state()
    legacy = config["legacy"]
    docker("stop", "-t", "2", legacy["edge"], legacy["ingest"])
    seed()
    docker("stop", "-t", "1", legacy["server"])
    finish_adoption(state)


def finish_adoption(state):
    save("current.json", dict(state, adopting=True))
    resume()
    activate(state["release"]["staged"])
    check()
    state.pop("adopting", None)
    save("current.json", state)


def freeze(kind, route, release):
    write(STATE / kind / "staging", str(route))
    name = active(kind)
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        try:
            if not command(kind, name, "status") or command(kind, name, "freeze"):
                return
        except (ConnectionError, FileNotFoundError):
            status = container_status(name)
            if status in ("exited", "dead"):
                docker("rm", "-v", name)
            if status in ("", "exited", "dead"):
                launch(release, kind, name)
        time.sleep(0.1)
    raise TimeoutError(f"{name} did not stop")


def restore(route):
    idle()
    state = read(ROOT / "current.json")
    if state:
        if state["seen"] != publication(read(ROOT / "bootstrap.json")):
            sys.exit(
                "Cannot undo adoption after a later release was applied. Use rollback."
            )
        if (ROOT / "pending").exists():
            reconcile(state)
    else:
        state = initial_state()
    legacy = config["legacy"]
    try:
        freeze("server", route, state["release"])
        freeze("ingest", route, state["release"])
        for kind in ("server", "ingest"):
            command(kind, active(kind), "legacy")
        docker("start", legacy["server"], legacy["ingest"], legacy["edge"])
        url = endpoint(legacy["edge"], 80)
        ready(url + "/api/territories", lambda data: bool(json.loads(data)))
        ready(url + "/iris/health")
        ready(url + "/", lambda data: b"<html" in data.lower())
        (ROOT / "current.json").unlink(missing_ok=True)
        sync_directory(ROOT)
        route.unlink()
    except BaseException:
        stop_legacy()
        finish_adoption(state)
        raise
    sync_directory(route.parent)


def check():
    url = endpoint(router, 8080)
    ready(url + "/api/territories", lambda data: bool(json.loads(data)), timeout=3)
    ready(url + "/", lambda data: b"<html" in data.lower(), timeout=3)
    ready(url + "/iris/health", timeout=3)


def reconcile(state, rollback=False):
    pending = ROOT / "pending"
    if pending.exists():
        idle()
        remove_unused(set(names().values()) | set(state["names"].values()))
    for kind in KINDS:
        live = active(kind)
        committed = state["names"][kind]
        probe = live == committed and not pending.exists() and not rollback
        if probe and healthy(kind, live):
            continue
        if stopped(committed, missed_probe=probe):
            write(pending, state["release"]["commit"])
            name = candidate(kind)
            start(state["release"], kind, name)
            switch(kind, name)
            state["names"][kind] = name
            save("current.json", state)
        elif probe:
            raise RuntimeError(
                f"{live} is running but unresponsive; refusing automatic replacement"
            )
        elif live != committed:
            switch(kind, committed)
    if pending.exists():
        activate(state["release"]["staged"])
        check()
        cleanup()
        pending.unlink()


def deploy(state, release, seen):
    old = state["release"]
    hashes = {kind: fingerprint(release, kind) for kind in KINDS}
    changed = [kind for kind in KINDS if hashes[kind] != old["hashes"][kind]]
    client = release["images"]["server"] != old["images"]["server"]
    write(ROOT / "pending", release["commit"])
    try:
        staged = clients(release) if client else old["staged"]
        for kind in changed:
            name = candidate(kind)
            start(release, kind, name)
            switch(kind, name)
        if client:
            activate(staged)
        check()
        save(
            "current.json",
            {
                "release": dict(release, hashes=hashes, staged=staged),
                "previous": old,
                "seen": seen,
                "names": names(),
            },
        )
    except Exception as error:
        committed = read(ROOT / "current.json")
        if publication(release) > committed["seen"] and names() != committed["names"]:
            reason = (
                error.output
                if isinstance(error, subprocess.CalledProcessError)
                else None
            )
            save(
                "failed.json",
                {"publication": publication(release), "reason": reason or str(error)},
            )
        reconcile(committed)
        raise
    cleanup()
    (ROOT / "pending").unlink(missing_ok=True)
    print(release["commit"], *changed, "client" if client else "")


def main(args):
    with open(".lock", "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        match args:
            case ["prepare"]:
                prepare(published())
            case ["seed"]:
                seed()
            case ["adopt"]:
                adopt()
            case ["restore", route]:
                restore(Path(route))
            case ["sync"] | ["rollback"]:
                state = read(ROOT / "current.json")
                if not state:
                    staging = STATE / "server" / "staging"
                    if not staging.exists() or not Path(staging.read_text()).is_file():
                        sys.exit("adoption is not complete")
                    state = initial_state()
                if state.get("adopting") or any(
                    (STATE / kind / "staging").exists() for kind in ("server", "ingest")
                ):
                    idle()
                    stop_legacy()
                    finish_adoption(state)
                reconcile(state, rollback=args == ["rollback"])
                if args == ["rollback"]:
                    if not state["previous"]:
                        sys.exit("no previous release")
                    deploy(state, state["previous"], state["seen"])
                    return
                try:
                    release = published()
                except (
                    OSError,
                    KeyError,
                    TypeError,
                    ValueError,
                    subprocess.SubprocessError,
                ) as error:
                    print(f"Ignored live release: {error}", file=sys.stderr)
                    return
                if publication(release) > state["seen"]:
                    failed = read(ROOT / "failed.json")
                    if failed and publication(release) <= failed["publication"]:
                        print(
                            f"Skipped publication {publication(release)}: "
                            f"{failed['publication']} failed after switching: {failed['reason']}"
                        )
                        return
                    deploy(state, release, publication(release))
            case _:
                sys.exit("deploy.py prepare | seed | adopt | restore | sync | rollback")


config = read(ROOT / "config.json", {})
if config:
    project, network, prefix = (config[k] for k in ("project", "network", "prefix"))
    router = prefix + "-router"

if __name__ == "__main__":
    os.umask(0o077)
    main(sys.argv[1:])
