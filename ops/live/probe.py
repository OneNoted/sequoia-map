import base64
import collections
import contextlib
import datetime
import fcntl
import functools
import hashlib
import itertools
import json
import os
import re
import signal
import socket
import sqlite3
import ssl
import subprocess
import sys
import threading
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import deploy as controller
import faults
import h2.connection
import h2.settings
import httpx
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from deploy import active, docker, endpoint

directory = Path(__file__).resolve().parent
source = json.loads(Path("config.json").read_text())["source"]
registry = source.split("/")[0]
assert registry.startswith("127.0.0.1:")


controller.IMAGES = registry + "/"
controller.LIVE = source
os.umask(0o077)


def accept_probe(payload, bundle, commit):
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey

    key = Ed25519PublicKey.from_public_bytes(Path("probe.pub").read_bytes())
    key.verify(base64.b64decode(bundle), payload.encode())


def interrupt_switch(kind, name, action):
    controller.switch = original = switch
    if kind != "server":
        return original(kind, name)
    old = active(kind)
    if action == "interrupted":
        original(kind, name)
        os.kill(os.getpid(), signal.SIGKILL)
    target = old if action in ("freeze", "drain") else name
    socket_path = Path("state/server") / (target + ".sock")
    bypass = socket_path.with_suffix(".relay")
    docker("update", "--restart", "no", name)
    socket_path.rename(bypass)
    listener = socket.socket(socket.AF_UNIX)
    listener.bind(str(socket_path))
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
                if verb == action and action == "start":
                    docker("kill", name)
                    print("killed", action, flush=True)
                    continue
                with socket.socket(socket.AF_UNIX) as upstream:
                    upstream.settimeout(5)
                    try:
                        upstream.connect(str(bypass))
                    except ConnectionRefusedError:
                        return
                    upstream.sendall(payload)
                    upstream.shutdown(socket.SHUT_WR)
                    reply = upstream.makefile("rb").read()
                if (
                    verb == action or (action == "started" and verb == "start")
                ) and reply.startswith(b"ok\n"):
                    docker("kill", name)
                    print("killed", action, flush=True)
                connection.sendall(reply)

    thread = threading.Thread(target=relay)
    thread.start()
    try:
        original(kind, name)
    finally:
        finished.set()
        thread.join()
        listener.close()
        bypass.replace(socket_path)


if len(sys.argv) > 1:
    if sys.argv[1] != "untrusted":
        controller.verify = accept_probe
    if sys.argv[1] == "adopt" and not Path("fail-adoption").exists():
        seed = controller.seed
        original_docker = controller.docker

        def late_poll():
            seed()
            time.sleep(1.15)

        def final_poll(*args):
            value = original_docker(*args)
            if args[0] == "stop" and "map-proof-server-1" in args:
                with httpx.Client(trust_env=False) as feed:
                    feed.post(
                        endpoint("map-proof-feed", 16789) + "/repeat"
                    ).raise_for_status()
            return value

        controller.docker = final_poll
        controller.seed = late_poll
    if sys.argv[1] == "adopt" and Path("fail-adoption").exists():

        def fail(*_):
            assert (
                docker("inspect", "-f", "{{.State.Status}}", "map-proof-server-1")
                == "exited"
            )
            raise RuntimeError("injected post-stop failure")

        if Path("fail-adoption").read_text() == "mark":
            controller.save = fail
        else:
            controller.activate = fail
    action = sys.argv[1]
    if action == "restore":
        if Path("fail-undo").exists():
            step, mode = Path("fail-undo").read_text().split()
            if mode == "adoption":
                faults.adoption(step)
            else:
                faults.undo(step, mode)
        controller.main(sys.argv[1:])
        sys.exit(0)
    if action == "matrix":
        kind, step, mode, action = sys.argv[2:]
        faults.inject(kind, step, mode)
    elif action in (
        "interrupted",
        "ping",
        "freeze",
        "load",
        "drain",
        "start",
        "started",
    ):
        switch = controller.switch
        controller.switch = lambda kind, name: interrupt_switch(kind, name, sys.argv[1])
        action = "sync"
    controller.main(["sync" if action == "untrusted" else action])
    sys.exit(0)


key = Ed25519PrivateKey.generate()
Path("probe.pub").write_bytes(key.public_key().public_bytes_raw())
serial = itertools.count(1)
digests = {}


def publish(kind):
    refs = {}
    for service in ("server", "ingest", "edge"):
        tag = 2 if service == kind else 1
        if kind == "client" and service == "server":
            tag = 3
        if kind == "bad-edge":
            tag = {"server": 2, "ingest": 1, "edge": "bad"}[service]
        repo = registry + "/" + service
        image = f"{repo}:{tag}"
        if image not in digests:
            names = json.loads(
                docker("image", "inspect", "-f", "{{json .RepoDigests}}", image)
            )
            digests[image] = next(ref for ref in names if ref.startswith(repo + "@"))
        refs[service] = digests[image]
    api_key = "updated" if kind in ("server", "bad-edge") else "original"
    release = {
        "commit": hashlib.sha1(kind.encode()).hexdigest(),
        "images": refs,
        "api": api_key,
        "compose": Path("compose.yaml").read_text(),
        "run": next(serial),
        "attempt": 1,
    }
    payload = json.dumps(release)
    Path("proof.json").write_text(payload + "\n")
    Path("signature").write_text(base64.b64encode(key.sign(payload.encode())).decode())
    subprocess.run(
        [
            "bash",
            directory / "publish.sh",
            registry + "/server",
            "proof.json",
            "signature",
        ],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )


def deploy(action, success=True):
    process = subprocess.run(
        [sys.executable, "-B", __file__, action],
        check=False,
        timeout=110,
        capture_output=True,
        text=True,
    )
    if success != (process.returncode == 0):
        raise AssertionError((action, process.stdout, process.stderr))
    return process


base = endpoint("map-proof-proxy", 8443).replace("http:", "https:")
context = ssl.create_default_context(cafile="dynamic/test.crt")


def http():
    return httpx.Client(
        base_url=base,
        http2=True,
        verify=context,
        trust_env=False,
        headers={"Host": "map.seqwawa.com"},
        timeout=15,
    )


def valid(response):
    assert response.http_version == "HTTP/2", response.http_version
    response.raise_for_status()
    return response


connections = threading.local()


def client():
    if not hasattr(connections, "http"):
        connections.http = http()
    return connections.http


publish("before")
deploy("prepare")
run = uuid.uuid4().hex
counts = collections.Counter()
errors = []
stop = threading.Event()
seq = []
owners = []
seen = []
jobs = []


def sql(statement):
    return docker(
        "exec", "map-proof-postgres-1", "psql", "-U", "sequoia", "-Atc", statement
    )


def api(path, body=None, headers=None):
    return valid(
        client().request(
            "GET" if body is None else "POST", path, content=body, headers=headers
        )
    ).json()


def attestation():
    return {
        "validity_state": "valid",
        "server_host": "play.wynncraft.com",
        "observed_at": datetime.datetime.now(datetime.UTC).isoformat(),
    }


def b64(data):
    return base64.b64encode(data).decode()


def reporter():
    key = Ed25519PrivateKey.generate()
    public = b64(key.public_key().public_bytes_raw())
    digest = hashlib.sha256(public.encode()).hexdigest()
    proof = api("/v1/attest/challenge", json.dumps({"device_pubkey": public}).encode())
    world = attestation()
    account = uuid.uuid4().hex
    message = "\n".join(
        [
            "enroll",
            proof["challenge_id"],
            proof["nonce"],
            proof["server_id"],
            account,
            "Probe",
            digest,
            world["observed_at"],
        ]
    )
    data = {
        "world_attestation": world,
        "challenge_id": proof["challenge_id"],
        "server_id": proof["server_id"],
        "device_pubkey": public,
        "mojang_uuid": account,
        "mojang_username": "Probe",
        "device_sig": b64(key.sign(message.encode())),
    }
    response = api("/v1/enroll", json.dumps(data).encode())

    def send(update):
        body = json.dumps(
            {"world_attestation": attestation(), "updates": [update]}
        ).encode()
        timestamp, nonce = str(int(time.time())), uuid.uuid4().hex
        message = "\n".join(
            [
                "POST",
                "/v1/report/territory",
                timestamp,
                nonce,
                hashlib.sha256(body).hexdigest(),
                response["reporter_id"],
            ]
        )
        headers = {
            "Authorization": "Bearer " + response["token"],
            "X-Iris-Key-Id": digest[:16],
            "X-Iris-Ts": timestamp,
            "X-Iris-Nonce": nonce,
            "X-Iris-Sig": b64(key.sign(message.encode())),
        }
        return api("/iris/v1/report/territory", body, headers)

    return send


def report():
    number = len(jobs) + 1
    for index, send in enumerate(reporters):
        ident = f"{run}-{number}-{index}"
        ack = send(
            {
                "territory": "Report",
                "resources": {"ore": number},
                "idempotency_key": ident,
            }
        )
        assert ack["ok"] and ack["quorum"] == index and ack["accepted"] == index, ack
        counts["posts"] += 1
        if not index:
            time.sleep(0.06)
    jobs.append(ident)


def frame(stream):
    data = {}
    while True:
        line = next(stream, None)
        if line is None:
            raise EOFError("stream closed")
        if not line.strip():
            if "id" in data:
                event = json.loads(data["data"])
                assert event["seq"] == int(data["id"])
                return event
            data = {}
        else:
            field, _, value = line.partition(":")
            data[field] = value.strip()


def stream():
    with (
        http() as event_client,
        event_client.stream(
            "GET", "/api/events", headers={"Cookie": "seq_session=synthetic"}
        ) as response,
    ):
        connection = valid(response).iter_lines()
        while not stop.is_set():
            event = frame(connection)
            for change in event.get("changes", []):
                if change["territory"] == "Probe":
                    owners.append(int(change["guild"]["uuid"].split("-")[1]))
            position = event["seq"]
            if seq and position != seq[-1] + 1:
                raise ValueError(f"{seq[-1]} -> {position}")
            seq.append(position)
            counts["frames"] += 1


def sample():
    start = time.monotonic()
    html = valid(client().get("/")).content
    assert b"<html" in html.lower()
    asset = re.search(rb"(/?input-[a-f0-9]+\.css)", html).group().decode()
    assert len(valid(client().get("/" + asset.lstrip("/"))).content) > 1000
    counts["pages"] += 1
    value = int(api("/api/territories")["Probe"]["guild"]["uuid"].split("-")[1])
    if seen:
        assert seen[-1] <= value, (seen[-1], value)
    seen.append(value)
    counts["territories"] += 1
    with http() as viewer, viewer.stream("GET", "/api/events") as connection:
        frame(valid(connection).iter_lines())
    counts["seeds"] += 1
    counts["slowest_ms"] = max(
        counts["slowest_ms"], round((time.monotonic() - start) * 1000)
    )


def worker(function, interval):
    try:
        while not stop.is_set():
            start = time.monotonic()
            function()
            stop.wait(max(0, interval - time.monotonic() + start))
    except Exception as error:
        errors.append((function.__name__, repr(error)))
        stop.set()
        raise


def identities():
    names = [
        Path(f"state/{kind}/active").read_text()
        for kind in ("server", "ingest", "edge")
    ]
    names += [
        "map-proof-postgres-1",
        "map-proof-postgres-backup-1",
        "proof-live-router",
    ]
    rows = docker("inspect", "-f", "{{.Id}} {{.State.StartedAt}}", *names).splitlines()
    return dict(zip(("server", "ingest", "edge", "db", "backup", "router"), rows))


def release(kind, action):
    before = identities()
    prior = counts.copy()
    started = time.monotonic()
    time.sleep(0.55)
    deploy(action)
    page = valid(client().get("/"))
    assert (b" updated</title>" in page.content) == (
        kind == "client" and action == "sync"
    )
    assert (page.headers.get("X-Probe") == "updated") == (
        kind == "edge" and action == "sync"
    )
    time.sleep(1.3)
    after = identities()
    changed = [key for key in before if before[key] != after[key]]
    assert changed == ([] if kind == "client" else [kind]), changed
    delta = counts - prior
    assert not errors and delta["frames"] >= 2, (errors, delta)
    print(kind, action, round(time.monotonic() - started, 2), dict(delta), flush=True)


def watch(stop_event, samples, changes=None):
    with http() as viewer:
        while not stop_event.is_set():
            try:
                response = viewer.get("/api/territories", timeout=12)
                try:
                    owner = valid(response).json()["Probe"]["guild"]["uuid"]
                except KeyError as error:
                    print(
                        "invalid territory response",
                        error,
                        response.headers.get("etag"),
                        response.content[:200],
                        active("server"),
                        flush=True,
                    )
                    raise
                samples[200] += 1
                if changes is not None and (not changes or owner != changes[-1][1]):
                    changes.append((time.monotonic(), owner))
            except httpx.HTTPStatusError as error:
                samples[error.response.status_code] += 1
            except (httpx.HTTPError, AssertionError, KeyError, ValueError) as error:
                samples[type(error).__name__] += 1
            stop_event.wait(0.04)


def cutover(fail, fail_restore=False, first_save=False):
    end = threading.Event()
    samples = collections.Counter()
    if fail:
        Path("fail-adoption").write_text("mark" if first_save else "activate")
    if fail_restore:
        Path("fail-undo").write_text(
            "idle fail" if first_save else "legacy-ingest fail"
        )
    worker = threading.Thread(target=watch, args=(end, samples))
    worker.start()
    try:
        process = subprocess.run(["bash", "cutover.sh"], timeout=130, check=False)
        assert bool(process.returncode) == fail
        if first_save:
            assert Path("timer").exists() and not Path("current.json").exists()
            deploy("sync")
        time.sleep(0.8)
        page = valid(client().get("/api/territories"))
        managed = not fail or fail_restore
        assert (page.headers.get("X-Map-Router") == "live") == managed
        assert bool(page.json()["Probe"])
        assert Path("dynamic/map-live.yaml").exists() == managed
        assert Path("timer").exists() == managed
        if managed:
            adopted(controller.initial_state())
    finally:
        end.set()
        worker.join()
        Path("fail-adoption").unlink(missing_ok=True)
        Path("fail-undo").unlink(missing_ok=True)
        print("cutover", "failure" if fail else "success", samples, flush=True)
    assert list(samples) == [200], samples


@contextlib.contextmanager
def dumping():
    sql("CREATE TABLE dump_pad AS SELECT repeat('x', 8388608) AS pad")
    proc = subprocess.Popen(
        [
            "docker",
            "exec",
            "map-proof-postgres-1",
            "pg_dump",
            "-U",
            "sequoia",
            "sequoia",
        ],
        stdout=subprocess.PIPE,
    )
    locks = """SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a USING(pid)
        WHERE a.application_name='pg_dump' AND mode='AccessShareLock' AND granted
        AND relation IN ('history_meta'::regclass, 'history_checkpoint'::regclass, 'canonical_report'::regclass)"""
    try:
        until = time.monotonic() + 10
        while int(sql(locks)) < 3:
            assert proc.poll() is None and time.monotonic() < until
            time.sleep(0.1)
        yield
        assert proc.poll() is None and int(sql(locks)) >= 3
    finally:
        proc.communicate(timeout=20)
        assert proc.returncode == 0
        sql("DROP TABLE dump_pad")


def adopted(state):
    assert consistent() == state
    assert Path("timer").exists() and Path("dynamic/map-live.yaml").exists()
    assert not any(
        Path("state", kind, "staging").exists() for kind in ("server", "ingest")
    )
    assert all(
        controller.stopped(name) for name in controller.config["legacy"].values()
    )
    assert sql("SELECT count(*) FROM _sqlx_migrations WHERE version=1000000") == "1"
    assert valid(client().get("/api/territories")).headers["X-Map-Router"] == "live"
    assert (
        controller.client_command(active("server"), "status")["current"]
        == state["release"]["staged"]
    )
    controller.check()


def failed_undo(step, mode="fail"):
    state = consistent()
    flag = Path("fail-undo")
    flag.write_text(f"{step} {mode}")
    if step == "migration":
        sql(
            "INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time) VALUES(1999999,'probe',true,'',1)"
        )
    try:
        process = subprocess.run(
            ["bash", "cutover.sh", "undo"],
            timeout=100,
            check=False,
            capture_output=True,
            text=True,
        )
        assert process.returncode, (step, process.stdout, process.stderr)
        if mode == "kill":
            assert "killed " + step in process.stdout and Path("timer").exists(), (
                process.stdout,
                process.stderr,
            )
            deploy("sync")
        elif mode == "adoption":
            assert "injected adoption " + step in process.stderr, process.stderr
            assert Path("timer").exists() and Path("dynamic/map-live.yaml").exists()
            deploy("sync")
        elif step == "later":
            assert "later release was applied" in process.stderr, process.stderr
        elif step == "migration":
            assert "not ready" in process.stderr, process.stderr
            assert (
                docker("inspect", "-f", "{{.State.ExitCode}}", "map-proof-server-1")
                != "0"
            )
        else:
            assert "injected " + step in process.stderr, process.stderr
        adopted(state)
    finally:
        flag.unlink()
        if step == "migration":
            sql("DELETE FROM _sqlx_migrations WHERE version=1999999")


def stalled(method, path):
    with socket.create_connection((base.split("/")[2].split(":")[0], 8443), 5) as conn:
        tls = ssl.create_default_context(cafile="dynamic/test.crt")
        tls.set_alpn_protocols(["h2"])
        wire = tls.wrap_socket(conn, server_hostname="map.seqwawa.com")
    assert wire.selected_alpn_protocol() == "h2"
    session = h2.connection.H2Connection()
    session.initiate_connection()
    session.update_settings({h2.settings.SettingCodes.INITIAL_WINDOW_SIZE: 0})
    session.send_headers(
        1,
        [
            (":method", method),
            (":path", path),
            (":scheme", "https"),
            (":authority", "map.seqwawa.com"),
            ("content-type", "application/json"),
        ],
        end_stream=method == "GET",
    )
    if method == "POST":
        session.send_data(1, b'{"device_pubkey":"')
    wire.sendall(session.data_to_send())
    return wire


def live_viewer(end, samples):
    with http() as viewer:
        while not end.is_set():
            try:
                with viewer.stream("GET", "/api/events", timeout=5) as response:
                    lines = valid(response).iter_lines()
                    while not end.is_set():
                        frame(lines)
                        samples["frames"] += 1
            except (httpx.HTTPError, EOFError):
                if not end.is_set():
                    samples["reconnects"] += 1
                    end.wait(0.25)


def consistent():
    state = controller.read(Path("current.json"))
    names = controller.names()
    assert state["names"] == names and not Path("pending").exists(), (
        state["names"],
        names,
    )
    assert set(names.values()) == set(
        docker(
            "ps",
            "-a",
            "--filter",
            "label=io.sequoia.controller=proof-live",
            "--format",
            "{{.Names}}",
        ).splitlines()
    )
    writers()
    assert api("/api/territories")["Probe"]
    valid(client().get("/iris/health"))
    return state


def ingest_path(name="sequoia-ingest.db"):
    return Path(
        docker("volume", "inspect", "-f", "{{.Mountpoint}}", "map-proof_ingest-data"),
        name,
    )


def schema():
    release = consistent()["release"]
    name = controller.candidate("ingest")
    empty = ingest_path("empty.db")
    assert not empty.exists()
    controller.start(
        dict(
            release, compose=release["compose"].replace("sequoia-ingest.db", "empty.db")
        ),
        "ingest",
        name,
    )
    controller.command("ingest", name, "take")
    controller.command("ingest", name, "cancel")
    controller.cleanup()
    with contextlib.closing(sqlite3.connect(empty)) as db:
        assert db.execute(
            "SELECT type FROM sqlite_master WHERE name='raw_reports'"
        ).fetchone() == ("view",)
        assert db.execute(
            "SELECT tbl_name FROM sqlite_master WHERE name='idx_raw_reports_received_at'"
        ).fetchone() == ("managed_reports",)
        assert db.execute("SELECT count(*) FROM reporters").fetchone() == (0,)
    with contextlib.closing(sqlite3.connect(ingest_path())) as db:
        db.execute("ALTER TABLE reporters DROP COLUMN last_attested_at")
        db.commit()
        old = active("ingest")
        publish("ingest")
        deploy("sync")
        assert active("ingest") != old
        assert db.execute(
            "SELECT count(*) FROM reporters WHERE last_attested_at IS NULL"
        ).fetchone() == (0,)
    deploy("rollback")


def late_rename(kind):
    old = active(kind)
    name = controller.candidate(kind)
    controller.start(consistent()["release"], kind, name)
    path = Path("state", kind, name + ".sock")
    offer = path.with_suffix(".ready")
    resumed = []

    def stall():
        assert offer.read_text() == name
        docker("pause", controller.router)
        try:
            docker("kill", name)
            time.sleep(8.5)
            assert controller.command(kind, old, "status")
            try:
                offer.replace(path.parent / "active")
            except FileNotFoundError:
                resumed.append(old)
        finally:
            docker("unpause", controller.router)

    with contextlib.suppress(subprocess.CalledProcessError):
        faults.intercept(
            path, "take", "stall", stall, lambda: controller.switch(kind, name)
        )
    assert resumed == [active(kind)]
    controller.cleanup()


def cold_rename(kind):
    state = consistent()
    old = active(kind)
    name = controller.candidate(kind)
    controller.write(Path("pending"), state["release"]["commit"])
    controller.start(state["release"], kind, name)
    path = Path("state", kind, name + ".sock")
    started = time.monotonic()
    docker("kill", old)

    def restart():
        docker("kill", name)
        assert path.with_suffix(".ready").read_text() == name
        docker("start", old)
        deadline = time.monotonic() + 3
        while not controller.healthy(kind, old):
            assert time.monotonic() < deadline
            time.sleep(0.03)

    try:
        faults.intercept(
            path, "take", "rename", restart, lambda: controller.switch(kind, name)
        )
    except subprocess.CalledProcessError as error:
        assert "rename" in error.output and name + ".ready" in error.output, (
            error.output
        )
    else:
        raise AssertionError("late rename succeeded")
    assert time.monotonic() - started < 5

    def tick():
        assert active(kind) == old
        writers()
        owner = api("/api/territories")["Probe"]["guild"]["uuid"]
        valid(client().get("/iris/health"))
        if kind == "ingest":
            ident = uuid.uuid4().hex
            assert reporter()(
                {
                    "territory": "Report",
                    "resources": {"ore": 42},
                    "idempotency_key": ident,
                }
            )["ok"]
            with contextlib.closing(sqlite3.connect(ingest_path())) as db:
                assert db.execute(
                    "SELECT count(*) FROM raw_reports WHERE payload LIKE ?",
                    ("%" + ident + "%",),
                ).fetchone() == (1,)
        while api("/api/territories")["Probe"]["guild"]["uuid"] == owner:
            assert time.monotonic() - started < 8
            time.sleep(0.05)
        deploy("sync")
        assert consistent() == state

    observe(kind + " cold rename", tick)


@contextlib.contextmanager
def locked(table):
    with subprocess.Popen(
        [
            "docker",
            "exec",
            "-i",
            "map-proof-postgres-1",
            "psql",
            "-U",
            "sequoia",
            "-XAtq",
            "-v",
            "ON_ERROR_STOP=1",
        ],
        text=True,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
    ) as proc:
        try:
            print(
                f"BEGIN; LOCK {table} IN ACCESS EXCLUSIVE MODE; SELECT 1;",
                file=proc.stdin,
                flush=True,
            )
            assert proc.stdout.readline().strip() == "1"
            yield
        finally:
            proc.communicate("ROLLBACK;\n", timeout=5)
            assert proc.returncode == 0


def lose_lease(step):
    old = active("server")
    name = controller.candidate("server")
    controller.start(consistent()["release"], "server", name)
    offer = Path("state/server", name + ".ready")

    def blocked(table):
        deadline = time.monotonic() + 2
        while (
            sql(f"""SELECT count(*) FROM pg_locks JOIN pg_stat_activity USING(pid)
            WHERE application_name='{name}' AND relation='{table}'::regclass AND NOT granted""")
            == "0"
        ):
            assert time.monotonic() < deadline, step

    def terminate():
        assert (
            sql(f"""SELECT pg_terminate_backend(pid, 1000)
            FROM pg_locks JOIN pg_stat_activity USING(pid)
            WHERE application_name='{name}' AND locktype='advisory'
            AND classid=0 AND objid=1936548176 AND granted""")
            == "t"
        )

    deadline = time.monotonic() + 10
    while not controller.command("server", old, "freeze"):
        assert time.monotonic() < deadline
        time.sleep(0.04)
    with ThreadPoolExecutor(max_workers=1) as pool, contextlib.ExitStack() as locks:
        table = "map_writer" if step == "acquire" else "history_meta"
        with locked(table):
            take = pool.submit(controller.command, "server", name, "take")
            blocked(table)
            if step == "verify":
                locks.enter_context(locked("map_writer"))
            else:
                terminate()
                if step == "recover":
                    controller.command("server", old, "start")
        if step == "verify":
            blocked("map_writer")
            assert offer.read_text() == name
            terminate()
    error = take.exception()
    assert isinstance(error, RuntimeError) and "refused take" in str(error), error
    assert not offer.exists()
    controller.command("server", old, "start")
    assert active("server") == old
    writers()
    controller.cleanup()


def failed_publication():
    def swaps():
        logs = subprocess.check_output(
            ["docker", "logs", controller.router], stderr=subprocess.STDOUT, text=True
        )
        return re.findall(r"server: (\S+) -> (\S+)", logs)

    state = consistent()
    old = active("server")
    count = len(swaps())
    publish("bad-edge")
    deploy("sync", success=False)
    assert consistent() == state
    for _ in range(2):
        result = deploy("sync")
        assert (
            "Skipped publication" in result.stdout
            and "edge failed readiness check" in result.stdout
        ), result
    forward, back = swaps()[count:]
    assert forward[0] == old and forward[1] != old and back == forward[::-1]
    publish("server")
    deploy("sync")
    assert active("server") != old and consistent()["seen"] > state["seen"]
    deploy("rollback")


def reuse(kind, expired):
    state = consistent()
    original = active(kind)
    name = controller.candidate(kind)
    controller.write(Path("pending"), state["release"]["commit"])
    controller.start(state["release"], kind, name)
    if kind == "server":
        with controller.HTTP.open(
            endpoint(name, 3000) + "/api/territories", timeout=3
        ) as response:
            assert json.load(response)["Probe"]["guild"]["uuid"]
    if expired:
        path = Path("state", kind, name + ".sock")
        offers = []
        with contextlib.suppress(subprocess.CalledProcessError):
            faults.intercept(
                path,
                "cancel",
                "timeout",
                lambda: offers.append(path.with_suffix(".ready").read_text()),
                lambda: controller.switch(kind, name),
            )
        assert offers == [name]
        deadline = time.monotonic() + 12
        while not controller.command(kind, original, "status"):
            assert time.monotonic() < deadline
            time.sleep(0.1)
        writers()
        state["names"][kind] = name
        controller.save("current.json", state)
    else:
        controller.switch(kind, name)
    target = state["names"][kind]
    victim = active(kind)
    assert victim != target
    docker("update", "--restart", "no", victim)
    if kind == "server":

        def owner():
            return int(api("/api/territories")["Probe"]["guild"]["uuid"].split("-")[1])

        def wait_for(number):
            until = time.monotonic() + 5
            while owner() < number:
                assert time.monotonic() < until
                time.sleep(0.04)

        first = owner()
        wait_for(first + 2)
        floor = int(sql("SELECT seq_reserved_through FROM history_meta"))
        last = owner()
    else:
        send = reporter()
        ident = uuid.uuid4().hex

        def post(index):
            assert send(
                {
                    "territory": "Report",
                    "resources": {"ore": 42},
                    "idempotency_key": f"{ident}-{index}",
                }
            )["ok"]

        post(1)
    docker("kill", victim)
    controller.reconcile(controller.read(Path("current.json")))
    assert active(kind) == target
    if kind == "server":
        wait_for(last + 2)
        rows = sql(f"""SELECT substring(g.uuid from '^guild-([0-9]+)$')::int, stream_seq FROM history_fact f
        JOIN history_territory t ON t.id=f.territory_id JOIN history_guild g ON g.id=f.guild_id
        WHERE t.name='Probe' AND f.source=1 AND substring(g.uuid from '^guild-([0-9]+)$')::int BETWEEN {first} AND {last + 2}
        ORDER BY stream_seq""")
        facts = [tuple(map(int, row.split("|"))) for row in rows.splitlines()]
        assert [n for n, _ in facts] == list(range(first, last + 3)), facts
        assert facts[-3][1] <= floor < facts[-2][1] < facts[-1][1], (facts, floor)
        print("recovered", facts, "above", floor, flush=True)
    else:
        post(2)
        with contextlib.closing(sqlite3.connect(ingest_path())) as db:
            keys = db.execute(
                "SELECT id, json_extract(payload,'$.idempotency_key') FROM raw_reports WHERE payload LIKE ? ORDER BY id",
                ("%" + ident + "%",),
            ).fetchall()
            assert [key for _, key in keys] == [ident + "-1", ident + "-2"] and keys[1][
                0
            ] == keys[0][0] + 1, keys


def iris_locked():
    with ingest_path("sequoia-ingest.db.writer").open() as lease:
        try:
            fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
    return False


def released(kind):
    if kind == "ingest":
        return not iris_locked()
    return (
        sql(
            "SELECT count(*) FROM pg_locks WHERE locktype='advisory' AND classid=0 AND objid=1936548176 AND granted"
        )
        == "0"
    )


def writers():
    names = controller.names()
    assert all(controller.healthy(kind, name) for kind, name in names.items())
    for kind in ("server", "ingest"):
        for path in Path("state", kind).glob("*.sock"):
            if path.stem == names[kind]:
                continue
            if not controller.stopped(path.stem):
                assert not controller.command(kind, path.stem, "status")
        assert not list(Path("state", kind).glob("*.ready"))
    assert iris_locked()
    assert (
        sql("""SELECT w.instance FROM map_writer w JOIN pg_locks l ON l.pid=w.backend
        WHERE l.locktype='advisory' AND l.classid=0 AND l.objid=1936548176 AND l.granted""")
        == names["server"]
    )


gaps = {}
restart_reads = collections.Counter()
stalled_reads = collections.Counter()
ordinary_reads = collections.Counter()


def observe(label, inject, *, restart=False, stalled=False, bound=13):
    end = threading.Event()
    samples = collections.Counter()
    polls = len(docker("logs", "map-proof-feed").splitlines())
    changes = []
    watching = threading.Thread(target=watch, args=(end, samples, changes))
    watching.start()
    stream_reader = threading.Thread(target=live_viewer, args=(end, samples))
    stream_reader.start()
    try:
        inject()
        deadline = time.monotonic() + 14
        owner = api("/api/territories")["Probe"]["guild"]["uuid"]
        while api("/api/territories")["Probe"]["guild"]["uuid"] == owner:
            assert time.monotonic() < deadline
            time.sleep(0.1)
        with http() as viewer, viewer.stream("GET", "/api/events") as connection:
            frame(valid(connection).iter_lines())
        assert controller.healthy("server", active("server"))
    finally:
        end.set()
        watching.join()
        stream_reader.join()
        ticks = [
            float(row.split()[1])
            for row in docker("logs", "map-proof-feed").splitlines()[polls - 1 :]
        ]
        gap = max((b - a for a, b in itertools.pairwise(ticks)), default=0)
        public_gap = max(
            (b[0] - a[0] for a, b in itertools.pairwise(changes)), default=0
        )
        gaps[label] = max(gap, public_gap)
        print(
            label,
            samples,
            "poll",
            round(gap, 3),
            "public",
            round(public_gap, 3),
            flush=True,
        )
    assert samples[200] and samples["frames"] and gaps[label] <= bound
    reads = samples.copy()
    del reads["frames"], reads["reconnects"]
    if restart:
        restart_reads.update(reads)
    elif stalled:
        stalled_reads.update(reads)
    else:
        ordinary_reads.update(reads)
    consistent()


def fault_case(kind, cold, step, mode):
    if mode == "both":
        Path("timer").unlink()
    if cold:
        old = active(kind)
        docker("update", "--restart", "no", old)
        docker("kill", old)
    result = subprocess.run(
        [
            sys.executable,
            "-B",
            __file__,
            "matrix",
            kind,
            step,
            mode,
            "sync" if cold else "rollback",
        ],
        check=False,
        timeout=100,
        capture_output=True,
        text=True,
    )
    assert f"injected {kind} {step} {mode}" in result.stdout, (
        result.stdout,
        result.stderr,
    )
    if mode in ("kill", "both"):
        assert result.returncode == -signal.SIGKILL
    if mode == "both":
        moment = float(
            result.stdout.split(f"injected {kind} {step} {mode} ")[1].split()[0]
        )
        docker("start", controller.router)
        controller.idle()
        if step == "take":
            while not released(kind):
                assert time.monotonic() - moment < 4.5
                time.sleep(0.04)
            elapsed = time.monotonic() - moment
            assert elapsed <= 4.5
            print("released", kind, round(elapsed, 3), flush=True)
        owner = api("/api/territories")["Probe"]["guild"]["uuid"]
        while (
            not controller.healthy(kind, active(kind))
            or api("/api/territories")["Probe"]["guild"]["uuid"] == owner
        ):
            assert time.monotonic() - moment < 13
            time.sleep(0.1)
        elapsed = time.monotonic() - moment
        assert elapsed <= 13 and not Path("timer").exists()
        writers()
        print("autonomous", kind, step, round(elapsed, 3), flush=True)
        Path("timer").touch()
    elif not cold and kind != "edge":
        controller.idle()
        deadline = time.monotonic() + 12
        while not controller.command(kind, active(kind), "status"):
            assert time.monotonic() < deadline
            time.sleep(0.1)
    deploy("sync")
    state = consistent()
    deploy("rollback")
    assert (
        controller.read(Path("current.json"))["release"]["commit"]
        == state["previous"]["commit"]
    )


def matrix():
    cases = collections.Counter()
    for kind in controller.KINDS:
        publish("before")
        deploy("sync")
        publish(kind)
        deploy("sync")
        for cold in (False, True):
            steps = list(faults.steps(kind, cold))
            if kind != "edge":
                steps.append("cancel")
            for step in sorted(
                steps, key=lambda step: step not in ("take", "record", "cancel")
            ):
                modes = ["router", "fail", "kill"] if step != "cancel" else []
                if step in ("cancel", "take", "start", "status"):
                    modes.append("timeout")
                if (
                    not cold
                    and step in ("freeze", "take", "start")
                    or (kind != "edge" and step == "record")
                ):
                    modes.insert(0, "both")
                for mode in modes:
                    label = f"{kind} {'cold' if cold else 'warm'} {step} {mode}"
                    observe(
                        label,
                        functools.partial(fault_case, kind, cold, step, mode),
                        restart=mode in ("router", "both"),
                        stalled=cold
                        and mode == "timeout"
                        and step in ("take", "cancel"),
                    )
                    cases[kind, cold, mode] += 1
        print("matrix", sum(cases.values()), cases, flush=True)


def reject():
    before = identities()
    result = deploy("untrusted")
    assert "Ignored live release" in result.stderr and "gh" in result.stderr, (
        result.stderr
    )
    print(result.stderr.strip().splitlines()[0][:150], flush=True)
    assert identities() == before


def unmanaged():
    for kind in ("server", "ingest"):
        name = f"map-proof-unmanaged-{kind}"
        proc = subprocess.run(
            [
                "docker",
                "compose",
                "-p",
                "map-proof",
                "--env-file",
                ".env",
                "-f",
                "compose.yaml",
                "-f",
                "network.json",
                "run",
                "--rm",
                "--no-deps",
                "--name",
                name,
                "--pull",
                "never",
                "--entrypoint",
                f"/app/sequoia-{kind}",
                "-T",
                kind,
            ],
            timeout=15,
            check=False,
            capture_output=True,
            text=True,
            env={
                "PATH": os.environ["PATH"],
                f"SEQUOIA_{kind.upper()}_IMAGE": f"map-proof-{kind}:1",
            },
        )
        assert proc.returncode != 0 and (
            "already has a writer" in proc.stderr
            or "WouldBlock" in proc.stderr
            or "lock" in proc.stderr.lower()
        ), (proc.returncode, proc.stderr)
        legacy = f"map-proof-{kind}-1"
        docker("update", "--restart", "no", legacy)
        docker("start", legacy)
        result = subprocess.run(
            ["docker", "wait", legacy],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        assert int(result.stdout) != 0
        print(
            "fenced",
            kind,
            docker("inspect", "-f", "{{.State.ExitCode}}", legacy),
            flush=True,
        )


def kill_at(action):
    publish("server")
    prior = active("server")
    result = deploy(action, success=False)
    assert "killed " + action in result.stdout, (result.stdout, result.stderr)
    assert active("server") == prior and not controller.stopped(prior)


def interrupted():
    publish("server")
    old = active("server")
    result = deploy("interrupted", success=False)
    assert result.returncode == -signal.SIGKILL and active("server") != old
    deploy("sync")
    assert active("server") != old
    assert controller.read(Path("current.json"))["names"] == controller.names()


def miss():
    old = active("server")
    docker("pause", old)
    try:
        result = deploy("sync", success=False)
        assert "refusing automatic replacement" in result.stderr, result.stderr
        assert active("server") == old
        assert docker("inspect", "-f", "{{.State.Status}}", old) == "paused"
    finally:
        docker("unpause", old)


def blocked_commit():
    lock = subprocess.Popen(
        [
            "docker",
            "exec",
            "map-proof-postgres-1",
            "psql",
            "-U",
            "sequoia",
            "-Atc",
            "BEGIN; LOCK history_fact IN ACCESS EXCLUSIVE MODE; SELECT pg_sleep(4); COMMIT",
        ],
        stdout=subprocess.DEVNULL,
    )
    try:
        until = time.monotonic() + 3
        while (
            sql(
                "SELECT count(*) FROM pg_locks WHERE relation='history_fact'::regclass AND NOT granted"
            )
            == "0"
        ):
            assert time.monotonic() < until
            time.sleep(0.1)
        start = time.monotonic()
        with http() as viewer, viewer.stream("GET", "/api/events") as connection:
            frame(valid(connection).iter_lines())
        elapsed = time.monotonic() - start
        assert elapsed < 1 and lock.poll() is None
        print("SSE seed during blocked commit", round(elapsed, 3), flush=True)
    finally:
        assert lock.wait(timeout=6) == 0


def crash_loop():
    old = active("server")
    docker(
        "exec",
        "--user",
        "0",
        old,
        "sh",
        "-ec",
        "mv /app/sequoia-server /app/original; ln -s /bin/false /app/sequoia-server",
    )
    docker("restart", "-t", "1", old)
    until = time.monotonic() + 8
    while docker("inspect", "-f", "{{.State.Status}}", old) != "restarting":
        assert time.monotonic() < until
        time.sleep(0.1)
    deploy("sync")
    assert active("server") != old


def undo_dead(kind, fault):
    name = active(kind)
    obstacle = Path("state", kind, "blocked.ready")
    if fault == "restarting":
        obstacle.mkdir()
        docker("restart", "-t", "1", name)
        deadline = time.monotonic() + 10
        while (
            controller.container_status(name) != "restarting"
            or int(docker("inspect", "-f", "{{.RestartCount}}", name)) < 2
        ):
            assert time.monotonic() < deadline
            time.sleep(0.05)
    else:
        docker("kill", name)
        if fault == "missing":
            docker("rm", "-v", name)
            Path("state", kind, name + ".sock").unlink(missing_ok=True)
    started = time.monotonic()
    try:
        subprocess.run(["bash", "cutover.sh", "undo"], check=True, timeout=90)
        elapsed = time.monotonic() - started
        assert elapsed < 60
        assert not Path("current.json").exists() and not Path("timer").exists()
        assert not Path("dynamic/map-live.yaml").exists()
        assert not controller.command(kind, name, "status")
        time.sleep(0.5)
        response = valid(client().get("/api/territories"))
        assert "X-Map-Router" not in response.headers and response.json()["Probe"]
        valid(client().get("/iris/health"))
        print("undo", kind, fault, round(elapsed, 3), flush=True)
    finally:
        if obstacle.exists():
            obstacle.rmdir()
    cutover(False)


def undo_mid_swap():
    state = consistent()
    name = controller.candidate("server")
    controller.write(Path("pending"), state["release"]["commit"])
    controller.start(state["release"], "server", name)
    path = Path("state/server", name + ".sock")
    undo = None

    def begin():
        nonlocal undo
        undo = subprocess.Popen(["bash", "cutover.sh", "undo"], stderr=subprocess.PIPE)
        time.sleep(0.65)
        assert Path("timer").exists()
        assert undo.poll() is None and not Path("state/server/staging").exists()

    faults.intercept(
        path, "take", "undo", begin, lambda: controller.switch("server", name)
    )
    _, errors = undo.communicate(timeout=90)
    assert undo.returncode == 0 and b"409" in errors, errors
    assert controller.stopped(name)


assert Path("state/server/staging").read_text() == ""
cutover(True, fail_restore=True, first_save=True)
subprocess.run(["bash", "cutover.sh", "undo"], check=True, timeout=90)
docker("exec", "map-proof-server-1", "touch", "/tmp/slow")
with dumping():
    started = time.monotonic()
    cutover(True)
    assert time.monotonic() - started > 5
docker("exec", "map-proof-server-1", "rm", "/tmp/slow")
last_legacy = int(api("/api/territories")["Probe"]["guild"]["uuid"].split("-")[1])
with dumping():
    cutover(False)
time.sleep(1.5)
first_live = int(api("/api/territories")["Probe"]["guild"]["uuid"].split("-")[1])
handover = sql(f"""SELECT substring(g.uuid from '^guild-([0-9]+)$')::int FROM history_fact f
JOIN history_territory t ON t.id=f.territory_id JOIN history_guild g ON g.id=f.guild_id
WHERE t.name='Probe' AND f.source=1 AND substring(g.uuid from '^guild-([0-9]+)$')::int BETWEEN {last_legacy} AND {first_live}
ORDER BY stream_seq""")
assert list(map(int, handover.splitlines())) == list(
    range(last_legacy, first_live + 1)
), handover
print("adoption", handover.splitlines(), "with a late poll and repeat", flush=True)


for action in ("verify", "archive"):
    docker("exec", active("server"), "/app/sequoia-server", "history", action)
for step, mode in itertools.product(faults.UNDO, ("fail", "kill")):
    observe(
        f"undo {step} {mode}",
        functools.partial(failed_undo, step, mode),
        bound=75 if step == "migration" and mode == "fail" else 13,
    )


def undo_and_adopt():
    with dumping():
        unchanged = identities()
        undo_mid_swap()
        assert unchanged == identities()
        assert not Path("dynamic/map-live.yaml").exists()
        assert not Path("timer").exists()
        assert sql("SELECT count(*) FROM _sqlx_migrations WHERE version=1000000") == "0"
        for kind in ("server", "ingest"):
            assert not controller.command(kind, active(kind), "status")
            assert not controller.stopped(controller.config["legacy"][kind])
        owner = api("/api/territories")["Probe"]["guild"]["uuid"]
        end = time.monotonic() + 4
        while api("/api/territories")["Probe"]["guild"]["uuid"] == owner:
            assert time.monotonic() < end
            time.sleep(0.1)
    cutover(True, fail_restore=True)


observe("undo during swap and pg_dump", undo_and_adopt)
for step in faults.ADOPTION:
    observe("adoption " + step, functools.partial(failed_undo, step, "adoption"))
for kind in ("server", "ingest"):
    for fault in ("killed", "restarting", "missing"):
        undo_dead(kind, fault)

reporters = [reporter(), reporter()]
report()
for function, interval in ((stream, 0), (sample, 0.1), (report, 0.5)):
    threading.Thread(target=worker, args=(function, interval), daemon=True).start()
try:
    for kind in ("server", "ingest", "edge", "client"):
        publish(kind)
        release(kind, "sync")
        release(kind, "rollback")
        if kind == "server":
            lookups = httpx.get(
                endpoint("map-proof-feed", 16789) + "/lookups", trust_env=False
            ).json()
            assert lookups == 1, lookups
            print("session lookups through two swaps", lookups, flush=True)
        unchanged = identities()
        deploy("sync")
        assert unchanged == identities()
finally:
    stop.set()
time.sleep(0.4)
assert not errors, errors
assert seq and seen
verify = f"""SELECT substring(g.uuid from '^guild-([0-9]+)$')::int FROM history_fact f
JOIN history_territory t ON t.id=f.territory_id JOIN history_guild g ON g.id=f.guild_id
WHERE t.name='Probe' AND f.source=1 AND substring(g.uuid from '^guild-([0-9]+)$')::int BETWEEN {seen[0]} AND {seen[-1]}
ORDER BY stream_seq"""
facts = list(map(int, sql(verify).splitlines()))
ticks = [
    float(row.split()[1])
    for row in docker("logs", "map-proof-feed").splitlines()
    if seen[0] <= int(row.split()[0]) <= seen[-1]
]
intervals = [b - a for a, b in itertools.pairwise(ticks)]
assert min(intervals) > 0.7 and max(intervals) < 1.4, intervals
print(f"poll spacing {min(intervals):.3f}..{max(intervals):.3f}s")
assert facts == list(range(seen[0], seen[-1] + 1)), facts
assert owners == list(range(owners[0], owners[-1] + 1)), owners
assert owners[0] <= seen[0] + 1 and owners[-1] >= seen[-1], (seen, owners)
print("ordered stream owners", owners[0], "through", owners[-1], flush=True)
print(
    f"{len(facts)} ordered polls, SSE {seq[0]}..{seq[-1]}, {dict(counts)}, no disconnect",
    flush=True,
)
query = f"SELECT idempotency_key FROM canonical_report WHERE idempotency_key LIKE '{run}-%' ORDER BY id"
deadline = time.monotonic() + len(jobs) + 10
while True:
    delivered = sql(query).splitlines()
    if delivered == jobs:
        break
    assert time.monotonic() < deadline, (len(delivered), len(jobs))
    time.sleep(2)
print(f"{len(jobs)} quorum reports delivered in order, zero errors")


blocked_commit()
before_faults = identities()
observe("failed publication", failed_publication)
for step in ("acquire", "recover", "verify"):
    observe("lost lease " + step, functools.partial(lose_lease, step))
observe("empty and migrated ingest", schema)
for kind in ("server", "ingest"):
    observe(kind + " late rename", functools.partial(late_rename, kind))
    cold_rename(kind)
    for expired in (False, True):
        observe(
            kind + (" expired" if expired else " return"),
            functools.partial(reuse, kind, expired),
        )
observe("crash loop", crash_loop)
publish("server")
observe("untrusted", reject)
observe("unmanaged", unmanaged)
for action in ("ping", "freeze", "load", "drain", "start", "started"):
    observe("kill at " + action, lambda action=action: kill_at(action))
observe("deployer killed", interrupted)
with stalled("GET", "/api/events"):
    observe("stalled stream", lambda: deploy("rollback"))
publish("ingest")
with stalled("POST", "/iris/v1/attest/challenge"):
    observe("stalled upload", lambda: deploy("sync"))
miss()
matrix()
after_faults = identities()
assert all(before_faults[key] == after_faults[key] for key in ("db", "backup"))

observe("undo after later release", lambda: failed_undo("later"))
print(
    "ordinary reads",
    ordinary_reads,
    "router restart reads",
    restart_reads,
    "dead instance with a stalled replacement",
    stalled_reads,
)
assert set(ordinary_reads) == {200}, ordinary_reads
print(
    "total", len(gaps), "largest gap", max(gaps.items(), key=lambda p: p[1]), flush=True
)
