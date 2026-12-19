import base64
import collections
import datetime
import hashlib
import itertools
import json
import re
import subprocess
import sys
import threading
import time
import urllib.request
import uuid
from pathlib import Path

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from deploy import HTTP, docker, endpoint

directory = Path(__file__).resolve().parent
source = json.loads(Path("config.json").read_text())["source"]
registry = source.split("/")[0]
assert registry.startswith("127.0.0.1:")


def publish(kind):
    refs = {}
    for service in ("server", "ingest", "edge"):
        tag = 2 if service == kind else 1
        if kind == "client" and service == "server":
            tag = 3
        repo = registry + "/" + service
        digests = json.loads(docker("image", "inspect", "-f", "{{json .RepoDigests}}", f"{repo}:{tag}"))
        refs[service] = next(ref for ref in digests if ref.startswith(repo + "@"))
    api_key = "updated" if kind == "server" else "original"
    subprocess.run(
        ["bash", directory / "publish.sh", registry + "/server", api_key, kind, json.dumps(refs)],
        check=True,
    )


def deploy(action):
    subprocess.run([sys.executable, directory / "deploy.py", action], check=True, timeout=100)


publish("before")
deploy("prepare")
base = endpoint("map-proof-proxy", 8080)
with HTTP.open(base + "/api/territories", timeout=3) as warm:
    assert warm.headers.get("X-Map-Router") == "live" and json.load(warm)["Probe"]
deploy("adopt")
run = uuid.uuid4().hex
counts = collections.Counter()
errors = []
stop = threading.Event()
seq = []
seen = []
jobs = []


def sql(statement):
    return docker("exec", "map-proof-postgres-1", "psql", "-U", "sequoia", "-Atc", statement)


def api(path, body=None, headers=None):
    req = urllib.request.Request(base + path, data=body, headers=headers or {})
    with HTTP.open(req, timeout=3) as response:
        return json.load(response)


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
        body = json.dumps({"world_attestation": attestation(), "updates": [update]}).encode()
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
        ack = send({"territory": "Report", "resources": {"ore": number}, "idempotency_key": ident})
        assert ack["ok"] and ack["quorum"] == index and ack["accepted"] == index, ack
        counts["posts"] += 1
        if not index:
            time.sleep(0.06)
    jobs.append(ident)


def frame(stream):
    data = {}
    while True:
        line = stream.readline()
        if not line:
            raise EOFError("stream closed")
        if not line.strip():
            if "id" in data:
                assert json.loads(data["data"])["seq"] == int(data["id"])
                return int(data["id"])
            data = {}
        else:
            field, _, value = line.decode().partition(":")
            data[field] = value.strip()


def stream():
    with HTTP.open(base + "/api/events", timeout=4) as connection:
        while not stop.is_set():
            position = frame(connection)
            if seq and position != seq[-1] + 1:
                raise ValueError(f"{seq[-1]} -> {position}")
            seq.append(position)
            counts["frames"] += 1


def sample():
    start = time.monotonic()
    with HTTP.open(base + "/", timeout=3) as page:
        html = page.read()
        assert b"<html" in html.lower()
        asset = re.search(rb"(/?input-[a-f0-9]+\.css)", html).group().decode()
    with HTTP.open(base + "/" + asset.lstrip("/"), timeout=3) as css:
        assert len(css.read()) > 1000
    counts["pages"] += 1
    value = int(api("/api/territories")["Probe"]["guild"]["uuid"].split("-")[1])
    if seen:
        assert seen[-1] <= value <= seen[-1] + 1, (seen[-1], value)
    seen.append(value)
    counts["territories"] += 1
    with HTTP.open(base + "/api/events", timeout=3) as connection:
        frame(connection)
    counts["seeds"] += 1
    counts["slowest_ms"] = max(counts["slowest_ms"], round((time.monotonic() - start) * 1000))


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
    names = [Path(f"state/{kind}/active").read_text() for kind in ("server", "ingest", "edge")]
    names += ["map-proof-postgres-1", "map-proof-postgres-backup-1", "proof-live-router"]
    rows = docker("inspect", "-f", "{{.Id}} {{.State.StartedAt}}", *names).splitlines()
    return dict(zip(("server", "ingest", "edge", "db", "backup", "router"), rows))


def release(kind, action):
    before = identities()
    prior = counts.copy()
    started = time.monotonic()
    time.sleep(0.55)
    deploy(action)
    with HTTP.open(base + "/", timeout=3) as page:
        assert (b" updated</title>" in page.read()) == (kind == "client" and action == "sync")
        assert (page.headers.get("X-Probe") == "updated") == (kind == "edge" and action == "sync")
    time.sleep(1.3)
    after = identities()
    changed = [key for key in before if before[key] != after[key]]
    assert changed == ([] if kind == "client" else [kind]), changed
    delta = counts - prior
    assert not errors and delta["frames"] >= 2, (errors, delta)
    print(kind, action, round(time.monotonic() - started, 2), dict(delta), flush=True)


reporters = [reporter(), reporter()]
report()
for function, interval in ((stream, 0), (sample, 0.1), (report, 0.5)):
    threading.Thread(target=worker, args=(function, interval), daemon=True).start()
try:
    for kind in ("server", "ingest", "edge", "client"):
        publish(kind)
        release(kind, "sync")
        release(kind, "rollback")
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
print(f"{len(facts)} ordered polls, SSE {seq[0]}..{seq[-1]}, {dict(counts)}, no disconnect", flush=True)
query = f"SELECT idempotency_key FROM canonical_report WHERE idempotency_key LIKE '{run}-%' ORDER BY id"
deadline = time.monotonic() + len(jobs) + 10
while True:
    delivered = sql(query).splitlines()
    if delivered == jobs:
        break
    assert time.monotonic() < deadline, (len(delivered), len(jobs))
    time.sleep(2)
print(f"{len(jobs)} quorum reports delivered in order, zero errors")
