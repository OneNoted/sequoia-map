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
        "gh",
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


def start(release, kind, name):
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
    url = endpoint(name, {"edge": 80, "server": 3000, "ingest": 3010}[kind])
    ready(url + ("/health" if kind == "ingest" else "/api/health"))
    if kind == "edge":
        ready(url + "/iris/health")
    if kind == "server":
        ready(url + "/", lambda body: b"<html" in body.lower())


def cleanup():
    keep = {active(kind) for kind in KINDS}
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
            (STATE / kind / f"{name}.sock").unlink(missing_ok=True)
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
            if answer in (b"busy\n", b"paused\n"):
                return False
            if answer != b"ok\n":
                raise RuntimeError(f"{name} refused {action}")
            reader.read()
            return True


def running(name):
    return docker("inspect", "-f", "{{.State.Status}}", name) == "running"


def healthy(kind, name):
    try:
        if not running(name):
            return False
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
    cold = kind != "edge" and not healthy(kind, old)
    if cold:
        command(kind, name, "cold")
        if old in docker("ps", "-a", "--format", "{{.Names}}").splitlines():
            if docker("inspect", "-f", "{{.State.Status}}", old) == "paused":
                docker("unpause", old)
            docker("update", "--restart", "no", old)
            docker("stop", "-t", "1", old)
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


def adopt():
    release = read(ROOT / "bootstrap.json")
    legacy = config["legacy"]
    docker("stop", "-t", "2", legacy["edge"], legacy["ingest"])
    seed()
    docker("stop", "-t", "1", legacy["server"])
    for kind in ("server", "ingest"):
        (STATE / kind / "staging").unlink()
        sync_directory(STATE / kind)
        command(kind, active(kind), "start")
    activate(release["staged"])
    check()
    save(
        "current.json",
        {
            "release": release,
            "previous": None,
            "seen": publication(release),
            "names": names(),
        },
    )


def restore():
    for kind in ("ingest", "server"):
        write(STATE / kind / "staging", "")
        name = active(kind)
        deadline = time.monotonic() + 20
        while True:
            try:
                if command(kind, name, "status") and not command(kind, name, "freeze"):
                    time.sleep(0.1)
                    if time.monotonic() < deadline:
                        continue
                    raise TimeoutError("writer did not stop")
            except (OSError, RuntimeError):
                docker("restart", "-t", "1", name)
                ready(
                    endpoint(name, 3000 if kind == "server" else 3010)
                    + ("/api/health" if kind == "server" else "/health")
                )
            command(kind, name, "legacy")
            break
    legacy = config["legacy"]
    docker("start", legacy["server"], legacy["ingest"], legacy["edge"])
    url = endpoint(legacy["edge"], 80)
    ready(url + "/api/territories", lambda data: bool(json.loads(data)))
    ready(url + "/iris/health")
    ready(url + "/", lambda data: b"<html" in data.lower())
    (ROOT / "current.json").unlink(missing_ok=True)
    sync_directory(ROOT)


def check():
    url = endpoint(router, 8080)
    ready(url + "/api/territories", lambda data: bool(json.loads(data)), timeout=3)
    ready(url + "/", lambda data: b"<html" in data.lower(), timeout=3)
    ready(url + "/iris/health", timeout=3)


def reconcile(state):
    idle()
    for kind in reversed(KINDS):
        name = state["names"][kind]
        if active(kind) != name:
            switch(kind, name)
    cleanup()
    for kind in ("server", "ingest"):
        name = active(kind)
        try:
            if running(name):
                command(kind, name, "start", timeout=1)
        except (OSError, RuntimeError, subprocess.SubprocessError):
            continue
    if (ROOT / "pending").exists() and healthy("server", active("server")):
        activate(state["release"]["staged"])
        (ROOT / "pending").unlink()


def deploy(state, release, seen):
    old = state["release"]
    repair = publication(release) == publication(old)
    hashes = (
        old["hashes"]
        if repair
        else {kind: fingerprint(release, kind) for kind in KINDS}
    )
    changed = [
        kind
        for kind in KINDS
        if hashes[kind] != old["hashes"][kind] or not healthy(kind, active(kind))
    ]
    if repair and not changed:
        return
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
        previous = (
            old if publication(release) != publication(old) else state["previous"]
        )
        save(
            "current.json",
            {
                "release": dict(release, hashes=hashes, staged=staged),
                "previous": previous,
                "seen": seen,
                "names": names(),
            },
        )
    except Exception:
        reconcile(state)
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
            case ["adopt"]:
                adopt()
            case ["restore"]:
                restore()
            case ["sync"] | ["rollback"]:
                if any(
                    (STATE / kind / "staging").exists() for kind in ("server", "ingest")
                ):
                    sys.exit("adoption is not complete")
                state = read(ROOT / "current.json")
                if (ROOT / "pending").exists():
                    reconcile(state)
                if args == ["rollback"]:
                    if not state["previous"]:
                        sys.exit("no previous release")
                    deploy(state, state["previous"], state["seen"])
                    return
                try:
                    deploy(state, state["release"], state["seen"])
                except (OSError, RuntimeError, subprocess.SubprocessError) as error:
                    print(f"Local recovery failed: {error}", file=sys.stderr)
                state = read(ROOT / "current.json")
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
                    deploy(state, release, publication(release))
            case _:
                sys.exit("deploy.py prepare | adopt | restore | sync | rollback")


config = read(ROOT / "config.json", {})
if config:
    project, network, prefix = (config[k] for k in ("project", "network", "prefix"))
    router = prefix + "-router"

if __name__ == "__main__":
    os.umask(0o077)
    main(sys.argv[1:])
