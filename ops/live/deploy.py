#!/usr/bin/env python3
import fcntl
import hashlib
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


def write(path, data):
    tmp = path.with_suffix(".tmp")
    tmp.write_text(data)
    tmp.replace(path)


def read(path, default=None):
    return json.loads(path.read_text()) if path.exists() else default


def active(kind):
    return (STATE / kind / "active").read_text()


def endpoint(name, port):
    ip = docker("inspect", "-f", "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}", name)
    return f"http://{ip}:{port}"


def ready(url, check=lambda body: True):
    deadline = time.monotonic() + 60
    while True:
        try:
            with HTTP.open(url, timeout=3) as response:
                if check(response.read()):
                    return
        except OSError:
            pass
        if time.monotonic() >= deadline:
            raise RuntimeError(f"not ready: {url}")
        time.sleep(0.2)


def pull(ref):
    if subprocess.run(
        ["docker", "image", "inspect", "-f", "{{.Id}}", ref],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    ).returncode:
        docker("pull", "-q", ref)


def verify(payload, bundle, commit):
    write(ROOT / "release.json", payload + "\n")
    write(ROOT / "bundle.json", bundle)
    run(
        "gh", "attestation", "verify", "release.json", "--bundle", "bundle.json",
        "--repo", REPO, "--deny-self-hosted-runners",
        "--cert-identity", f"https://github.com/{REPO}/.github/workflows/deploy-images.yml@refs/heads/main",
        "--source-ref", "refs/heads/main", "--source-digest", commit,
    )


def published():
    labels = json.loads(docker("buildx", "imagetools", "inspect", LIVE,
                               "--format", "{{json .Image.Config.Labels}}"))
    payload = labels["io.sequoia.release"]
    release = json.loads(payload)
    if not re.fullmatch("[0-9a-f]{40}", release["commit"]):
        raise ValueError("invalid release commit")
    verify(payload, labels["io.sequoia.bundle"], release["commit"])
    images = release["images"]
    if set(images) != set(KINDS) or any(
        not re.fullmatch(re.escape(IMAGES + kind) + "@sha256:[0-9a-f]{64}", images[kind])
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
    return json.loads(docker("exec", name, "/app/sequoia-server", "client-release", *args))


def compose(release, kind, name):
    volume = {"server": STORE, "ingest": "ingest-data"}.get(kind)
    app = {"image": release["images"][kind], "container_name": name, "pull_policy": "never"}
    override = {"services": {kind: app}, "networks": {"default": {"external": True, "name": network}}}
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
        app["environment"] = {"MAP_SERVER": f"{router}:3000", "MAP_INGEST": f"{router}:3010"}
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


def cleanup(name):
    if name.startswith(prefix + "-"):
        docker("rm", "-f", "-v", name)
        for kind in KINDS:
            (STATE / kind / f"{name}.sock").unlink(missing_ok=True)


def switch(kind, name):
    run(
        "curl",
        "--unix-socket",
        str(STATE / "admin.sock"),
        "--fail-with-body",
        "-sS",
        "-X",
        "POST",
        f"http://localhost/swap?service={kind}&name={name}",
    )


def command(kind, name, action, body=b""):
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(45)
        conn.connect(str(Path("state") / kind / f"{name}.sock"))
        conn.sendall(action.encode() + b"\n" + body)
        conn.shutdown(socket.SHUT_WR)
        if conn.makefile("rb").readline() != b"ok\n":
            raise RuntimeError(f"{name} refused {action}")


def prepare(release):
    STATE.mkdir()
    hashes = {kind: fingerprint(release, kind) for kind in KINDS}
    staged = clients(release)
    for kind in KINDS:
        directory = STATE / kind
        directory.mkdir()
        os.chown(directory, 10001, 10001)
        directory.chmod(0o750)
        name = f"{prefix}-{kind}-{uuid.uuid4().hex[:12]}"
        write(directory / "active", name if kind == "edge" else "")
        (directory / "active").chmod(0o644)
        write(directory / "bootstrap", name)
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
        start(release, kind, (STATE / kind / "bootstrap").read_text())
    seed()
    ready(endpoint(router, 8080) + "/api/territories", lambda data: bool(json.loads(data)))
    write(ROOT / "bootstrap.json", json.dumps(dict(release, hashes=hashes, staged=staged)))
    print("ready", endpoint(router, 8080))


def seed():
    with HTTP.open(
        endpoint(config["legacy"]["server"], 3000) + "/api/live/state", timeout=5
    ) as response:
        data = response.read()
    command("server", (STATE / "server/bootstrap").read_text(), "load", b"bootstrap\n" + data)


def adopt():
    release = read(ROOT / "bootstrap.json")
    legacy = config["legacy"]
    docker("stop", "-t", "2", legacy["edge"], legacy["ingest"])
    seed()
    docker("stop", "-t", "1", legacy["server"])
    for kind in ("server", "ingest"):
        name = (STATE / kind / "bootstrap").read_text()
        write(STATE / kind / "active", name)
        (STATE / kind / "active").chmod(0o644)
        command(kind, name, "start")
    name = active("server")
    current = client_command(name, "status")["current"]
    client_command(name, "activate", release.pop("staged"), "--expect", current or "none")
    write(ROOT / "current.json", json.dumps(release))
    write(ROOT / "seen.json", json.dumps(publication(release)))


def apply(release):
    hashes = {kind: fingerprint(release, kind) for kind in KINDS}
    old = read(ROOT / "current.json", {})
    old_hashes = old.get("hashes", {})
    changed = [kind for kind in KINDS if hashes[kind] != old_hashes.get(kind)]
    client = release["images"]["server"] != old.get("images", {}).get("server")
    if not changed and not client:
        return
    staged = clients(release) if client else None
    current = client_command(active("server"), "status")["current"] if staged else None
    prepared = {}
    switched = []
    try:
        for kind in changed:
            name = f"{prefix}-{kind}-{uuid.uuid4().hex[:12]}"
            prepared[kind] = name
            start(release, kind, name)
        for kind, name in prepared.items():
            previous = active(kind)
            switch(kind, name)
            switched.append((kind, previous))
        if staged:
            name = active("server")
            client_command(name, "activate", staged, "--expect", current or "none")
        url = endpoint(router, 8080)
        ready(url + "/api/territories", lambda data: bool(json.loads(data)))
        ready(url + "/", lambda data: b"<html" in data.lower())
        ready(url + "/iris/health")
    except Exception:
        for kind, previous in reversed(switched):
            switch(kind, previous)
        if staged and current:
            previous = active("server")
            now = client_command(previous, "status")["current"]
            if now == staged and now != current:
                client_command(previous, "activate", current, "--expect", now)
        raise
    else:
        for _, previous in switched:
            cleanup(previous)
    finally:
        for kind, name in prepared.items():
            if active(kind) != name:
                cleanup(name)
    write(ROOT / "current.json", json.dumps(dict(release, hashes=hashes)))
    print(release["commit"], *changed, "client" if client else "")


def deploy(release, rollback=False):
    old = read(ROOT / "current.json")
    if old and old["commit"] == release["commit"] and not rollback:
        return
    apply(release)
    if old and old != read(ROOT / "current.json"):
        write(ROOT / "previous.json", json.dumps(old))


if __name__ == "__main__":
    os.umask(0o077)
    config = read(ROOT / "config.json")
    project, network, prefix = (config[k] for k in ("project", "network", "prefix"))
    router = prefix + "-router"
    with open(".lock", "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        match sys.argv[1:]:
            case ["prepare"]:
                prepare(published())
            case ["adopt"]:
                adopt()
            case ["sync"]:
                try:
                    release = published()
                except Exception as error:
                    sys.exit(f"Ignored live release: {error}")
                if publication(release) > read(ROOT / "seen.json"):
                    deploy(release)
                    write(ROOT / "seen.json", json.dumps(publication(release)))
            case ["rollback"]:
                deploy(read(ROOT / "previous.json"), rollback=True)
            case _:
                sys.exit("deploy.py prepare | adopt | sync | rollback")
