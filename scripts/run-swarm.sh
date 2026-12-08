#!/usr/bin/env bash
# Phase 1+2+3: swarm — blob transfer, PoS audit, HLS transcode + kill failover.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

export CARGO_TARGET_DIR="${ROOT}/target"
BIN="${CARGO_TARGET_DIR}/debug/graft"
CLUSTER="${ROOT}/runs/cluster"
LOG_DIR="${CLUSTER}/logs"

PIDS=()

cleanup() {
  local code=$?
  for pid in "${PIDS[@]:-}"; do
    if kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    fi
  done
  if [[ $code -ne 0 ]]; then
    echo "swarm failed (exit=$code); recent logs:" >&2
    for f in "${LOG_DIR}"/node-*.log; do
      [[ -f "$f" ]] || continue
      echo "----- $(basename "$f") -----" >&2
      tail -n 60 "$f" >&2 || true
    done
  fi
}
trap cleanup EXIT

json_get() {
  local json="$1"
  local expr="$2"
  printf '%s' "${json}" | python3 -c "import json,sys; d=json.load(sys.stdin); print(${expr})"
}

# Control-plane calls: loopback listener (http port + 2000) with the node's bearer token.
ctl() {
  local idx="$1"
  shift
  curl -fsS -H "Authorization: Bearer $(cat "${CLUSTER}/node-${idx}/control.token")" "$@"
}

echo "==> building graft"
cargo build

rm -rf "${CLUSTER}"
mkdir -p "${LOG_DIR}"

# >=32KiB so FsStore writes a distinct .data file we can corrupt on disk.
python3 - <<'PY'
from pathlib import Path
path = Path("runs/cluster/test-payload.bin")
path.parent.mkdir(parents=True, exist_ok=True)
# 48 KiB of deterministic content
payload = (b"graft-phase2-" * 4000)[:48 * 1024]
path.write_bytes(payload)
print(f"wrote {path} ({len(payload)} bytes)")
PY

wait_http() {
  local port="$1"
  local name="$2"
  local i
  for i in $(seq 1 60); do
    if curl -fsS "http://127.0.0.1:${port}/status" >/dev/null 2>&1; then
      echo "    ${name} ready on :${port}"
      return 0
    fi
    sleep 0.25
  done
  echo "timeout waiting for ${name} on :${port}" >&2
  return 1
}

start_node() {
  local idx="$1"
  local port="$2"
  local http="$3"
  shift 3
  local datadir="${CLUSTER}/node-${idx}"
  mkdir -p "${datadir}"
  echo "==> starting node-${idx} (quic=${port} http=${http})"
  "${BIN}" \
    --port "${port}" \
    --http-port "${http}" \
    --http-listen "127.0.0.1:$((http + 2000))" \
    --data-dir "${datadir}" \
    --quota-mb 64 \
    --max-debt-bytes $((64 * 1024 * 1024)) \
    --work-first false \
    "$@" \
    >"${LOG_DIR}/node-${idx}.log" 2>&1 &
  PIDS+=("$!")
}

ledger_for_peer() {
  local status_json="$1"
  local peer_id="$2"
  printf '%s' "${status_json}" | python3 -c '
import json,sys
peer=sys.argv[1]
d=json.load(sys.stdin)
for row in d.get("ledger", []):
    if row["node_id"] == peer:
        print(json.dumps(row))
        break
else:
    raise SystemExit(f"peer {peer} not found in ledger")
' "${peer_id}"
}

echo "==> launching node-1"
start_node 1 4101 5101
wait_http 5101 node-1

NODE1_STATUS="$(curl -fsS http://127.0.0.1:5101/status)"
NODE1_ID="$(json_get "${NODE1_STATUS}" 'd["node_id"]')"
NODE1_TICKET="$(json_get "${NODE1_STATUS}" 'd["ticket"]')"
echo "    node-1 id=${NODE1_ID}"
echo "    node-1 ticket=${NODE1_TICKET}"

echo "==> launching node-2 and node-3 with --peer node-1"
start_node 2 4102 5102 --peer "${NODE1_TICKET}"
start_node 3 4103 5103 --peer "${NODE1_TICKET}"
wait_http 5102 node-2
wait_http 5103 node-3

NODE2_STATUS="$(curl -fsS http://127.0.0.1:5102/status)"
NODE3_STATUS="$(curl -fsS http://127.0.0.1:5103/status)"
NODE2_ID="$(json_get "${NODE2_STATUS}" 'd["node_id"]')"
NODE3_ID="$(json_get "${NODE3_STATUS}" 'd["node_id"]')"
NODE2_TICKET="$(json_get "${NODE2_STATUS}" 'd["ticket"]')"
echo "    node-2 id=${NODE2_ID}"
echo "    node-3 id=${NODE3_ID}"
echo "    active peer EndpointIds: ${NODE1_ID} ${NODE2_ID} ${NODE3_ID}"

echo "==> importing test payload on node-1"
IMPORT_JSON="$(ctl 1 -F "file=@${CLUSTER}/test-payload.bin" http://127.0.0.1:7101/import)"
HASH="$(json_get "${IMPORT_JSON}" 'd["hash"]')"
SIZE="$(json_get "${IMPORT_JSON}" 'd["size"]')"
echo "    imported hash=${HASH} size=${SIZE}"

if [[ -z "${HASH}" || "${SIZE}" -le 0 ]]; then
  echo "import failed: ${IMPORT_JSON}" >&2
  exit 1
fi

echo "==> fetching hash on node-2 from node-1 over iroh-blobs"
FETCH_BODY="$(python3 -c 'import json,sys; print(json.dumps({"hash":sys.argv[1],"peer":sys.argv[2]}))' "${HASH}" "${NODE1_TICKET}")"
FETCH_JSON="$(ctl 2 -H 'Content-Type: application/json' -d "${FETCH_BODY}" http://127.0.0.1:7102/fetch)"
VERIFIED="$(json_get "${FETCH_JSON}" 'd["verified"]')"
PINNED="$(json_get "${FETCH_JSON}" 'd["pinned"]')"
FETCH_HASH="$(json_get "${FETCH_JSON}" 'd["hash"]')"
echo "    fetch result: ${FETCH_JSON}"

if [[ "${VERIFIED}" != "True" && "${VERIFIED}" != "true" ]]; then
  echo "BLAKE3 verification failed on node-2" >&2
  exit 1
fi
if [[ "${PINNED}" != "True" && "${PINNED}" != "true" ]]; then
  echo "pin failed on node-2" >&2
  exit 1
fi
if [[ "${FETCH_HASH}" != "${HASH}" ]]; then
  echo "hash mismatch: imported=${HASH} fetched=${FETCH_HASH}" >&2
  exit 1
fi

# Give provider event handler a moment to record bytes_served.
sleep 0.5

echo "==> verifying Phase 2 ledger counters after transfer"
NODE1_STATUS="$(ctl 1 http://127.0.0.1:7101/status)"
NODE2_STATUS="$(ctl 2 http://127.0.0.1:7102/status)"
N1_LEDGER="$(ledger_for_peer "${NODE1_STATUS}" "${NODE2_ID}")"
N2_LEDGER="$(ledger_for_peer "${NODE2_STATUS}" "${NODE1_ID}")"
echo "    node-1 ledger[node-2]=${N1_LEDGER}"
echo "    node-2 ledger[node-1]=${N2_LEDGER}"

python3 - <<PY
import json,sys
size=int("${SIZE}")
n1=json.loads('''${N1_LEDGER}''')
n2=json.loads('''${N2_LEDGER}''')
if n1["bytes_served"] < size:
    raise SystemExit(f"node-1 bytes_served={n1['bytes_served']} expected>={size}")
if n2["bytes_received"] < size:
    raise SystemExit(f"node-2 bytes_received={n2['bytes_received']} expected>={size}")
print("    ledger counters OK")
PY

echo "==> Phase 1 swarm transfer OK"

echo "==> auditing node-2 from node-1 (expect PASS)"
AUDIT_BODY="$(python3 -c 'import json,sys; print(json.dumps({"hash":sys.argv[1],"peer":sys.argv[2]}))' "${HASH}" "${NODE2_TICKET}")"
AUDIT1="$(ctl 1 -H 'Content-Type: application/json' -d "${AUDIT_BODY}" http://127.0.0.1:7101/audit)"
echo "    audit pass result: ${AUDIT1}"
PASSED="$(json_get "${AUDIT1}" 'd["passed"]')"
if [[ "${PASSED}" != "True" && "${PASSED}" != "true" ]]; then
  echo "expected audit PASS, got: ${AUDIT1}" >&2
  exit 1
fi

DATA_FILE="${CLUSTER}/node-2/blobs/data/${HASH}.data"
echo "==> corrupting on-disk blob at ${DATA_FILE}"
if [[ ! -f "${DATA_FILE}" ]]; then
  echo "missing data file (payload may have been inlined): ${DATA_FILE}" >&2
  find "${CLUSTER}/node-2/blobs" -type f -print >&2 || true
  exit 1
fi
# Overwrite payload bytes with zeros while keeping file size.
python3 - <<PY
from pathlib import Path
p = Path("${DATA_FILE}")
size = p.stat().st_size
p.write_bytes(b"\x00" * size)
print(f"    corrupted {p} ({size} bytes)")
PY

echo "==> re-auditing node-2 from node-1 (expect FAIL + throttle)"
AUDIT2="$(ctl 1 -H 'Content-Type: application/json' -d "${AUDIT_BODY}" http://127.0.0.1:7101/audit)"
echo "    audit fail result: ${AUDIT2}"
PASSED2="$(json_get "${AUDIT2}" 'd["passed"]')"
THROTTLED="$(json_get "${AUDIT2}" 'd["throttled"]')"
FAILED="$(json_get "${AUDIT2}" 'd["audits_failed"]')"
if [[ "${PASSED2}" == "True" || "${PASSED2}" == "true" ]]; then
  echo "expected audit FAIL after corruption, got: ${AUDIT2}" >&2
  exit 1
fi
if [[ "${THROTTLED}" != "True" && "${THROTTLED}" != "true" ]]; then
  echo "expected throttled=true after audit fail, got: ${AUDIT2}" >&2
  exit 1
fi
if [[ "${FAILED}" -lt 1 ]]; then
  echo "expected audits_failed>=1, got: ${AUDIT2}" >&2
  exit 1
fi

NODE1_STATUS="$(ctl 1 http://127.0.0.1:7101/status)"
N1_LEDGER="$(ledger_for_peer "${NODE1_STATUS}" "${NODE2_ID}")"
echo "    node-1 ledger after fail: ${N1_LEDGER}"
python3 - <<PY
import json
row=json.loads('''${N1_LEDGER}''')
if not row["throttled"]:
    raise SystemExit("node-2 not flagged throttled in node-1 ledger")
if row["audits_failed"] < 1:
    raise SystemExit("audits_failed not updated")
print("    throttle flag OK")
PY

echo "==> Phase 2 reciprocity + PoS audit OK"
echo "    Node1=${NODE1_ID}"
echo "    Node2=${NODE2_ID} fetched+verified ${HASH}, then failed audit after corruption"
echo "    Node3=${NODE3_ID} online"

# ---------------------------------------------------------------------------
# Phase 3: distributed HLS transcode + resilient /blob fetch
# ---------------------------------------------------------------------------

echo "==> Phase 3: ensuring Node1 knows Node2 + Node3 tickets"
NODE3_TICKET="$(json_get "$(curl -fsS http://127.0.0.1:5103/status)" 'd["ticket"]')"
CONNECT2="$(python3 -c 'import json,sys; print(json.dumps({"peer":sys.argv[1]}))' "${NODE2_TICKET}")"
CONNECT3="$(python3 -c 'import json,sys; print(json.dumps({"peer":sys.argv[1]}))' "${NODE3_TICKET}")"
curl -fsS -H 'Content-Type: application/json' -d "${CONNECT2}" http://127.0.0.1:5101/connect >/dev/null
curl -fsS -H 'Content-Type: application/json' -d "${CONNECT3}" http://127.0.0.1:5101/connect >/dev/null
# Cross-link workers so Pull/fetch can dial either direction if needed.
curl -fsS -H 'Content-Type: application/json' -d "${CONNECT3}" http://127.0.0.1:5102/connect >/dev/null || true
curl -fsS -H 'Content-Type: application/json' -d "${CONNECT2}" http://127.0.0.1:5103/connect >/dev/null || true

echo "==> synthesizing test MP4 with ffmpeg (~6s, keyframes every 2s)"
ffmpeg -y -hide_banner -loglevel error \
  -f lavfi -i testsrc=size=320x240:rate=30 \
  -f lavfi -i sine=f=440:r=44100 \
  -t 6 -c:v mpeg4 -q:v 5 -c:a aac -ac 2 -shortest \
  -force_key_frames "expr:gte(t,n_forced*2)" \
  "${CLUSTER}/test-video.mp4"
ls -la "${CLUSTER}/test-video.mp4"

echo "==> POST /upload to Node1 (expect remote worker = Node3; Node2 is throttled)"
UPLOAD_JSON="$(ctl 1 -F "file=@${CLUSTER}/test-video.mp4" http://127.0.0.1:7101/upload)"
echo "    upload result: ${UPLOAD_JSON}"
MANIFEST_HASH="$(json_get "${UPLOAD_JSON}" 'd["manifest_hash"]')"
RAW_HASH="$(json_get "${UPLOAD_JSON}" 'd["raw_hash"]')"
WORKER="$(json_get "${UPLOAD_JSON}" 'd["worker"]')"
SEG_COUNT="$(json_get "${UPLOAD_JSON}" 'len(d.get("segments", []))')"

if [[ -z "${MANIFEST_HASH}" || "${MANIFEST_HASH}" == "None" ]]; then
  echo "missing manifest_hash: ${UPLOAD_JSON}" >&2
  exit 1
fi
if [[ "${SEG_COUNT}" -lt 1 ]]; then
  echo "expected HLS segments, got: ${UPLOAD_JSON}" >&2
  exit 1
fi
if [[ "${WORKER}" == "${NODE2_ID}" ]]; then
  echo "worker unexpectedly Node2 (throttled); got worker=${WORKER}" >&2
  exit 1
fi
if [[ "${WORKER}" != "${NODE3_ID}" && "${WORKER}" != "${NODE1_ID}" ]]; then
  echo "unexpected worker=${WORKER} (want Node3 or local Node1)" >&2
  exit 1
fi
echo "    raw=${RAW_HASH} manifest=${MANIFEST_HASH} worker=${WORKER} segments=${SEG_COUNT}"

SEG_HASHES="$(json_get "${UPLOAD_JSON}" 'json.dumps([s["hash"] for s in d["segments"]])')"
echo "    segment hashes: ${SEG_HASHES}"

echo "==> waiting for segment pins on Node1/2/3"
python3 - <<PY
import json, time, urllib.request

needed = set(json.loads('''${SEG_HASHES}'''))
needed.add("${MANIFEST_HASH}")
ports = [5101, 5102, 5103]
deadline = time.time() + 60
while time.time() < deadline:
    ok = True
    for port in ports:
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/status") as r:
            status = json.load(r)
        pins = {p["hash"] for p in status.get("pins", [])}
        missing = needed - pins
        if missing:
            ok = False
            break
    if ok:
        print("    all nodes pin manifest + segments")
        break
    time.sleep(0.5)
else:
    raise SystemExit("timeout waiting for pins on all nodes")
PY

# Remote-only retrieval: node-4 joins with an empty store, so every segment must be
# fetched from the nodes that pin them. (Deleting files under a live iroh-blobs store
# poisons its entries and cannot be recovered in-process, so we do not do that.)
echo "==> starting Node4 with an empty store (all segments must come from peers)"
start_node 4 4104 5104 --peer "${NODE1_TICKET}"
wait_http 5104 node-4
NODE4_TICKET="$(json_get "$(curl -fsS http://127.0.0.1:5104/status)" 'd["ticket"]')"
python3 -c 'import json,sys; print(json.dumps({"peer":sys.argv[1]}))' "${NODE2_TICKET}" >"${CLUSTER}/connect2.json"
python3 -c 'import json,sys; print(json.dumps({"peer":sys.argv[1]}))' "${NODE3_TICKET}" >"${CLUSTER}/connect3.json"
curl -fsS -H 'Content-Type: application/json' -d @"${CLUSTER}/connect2.json" http://127.0.0.1:5104/connect >/dev/null
curl -fsS -H 'Content-Type: application/json' -d @"${CLUSTER}/connect3.json" http://127.0.0.1:5104/connect >/dev/null

NODE2_PID="${PIDS[1]}"
echo "==> curling segments via Node4; kill -9 Node2 (pid=${NODE2_PID}) after first segment"
FIRST_SEG="$(json_get "${UPLOAD_JSON}" 'd["segments"][0]["hash"]')"
echo "    GET http://127.0.0.1:7104/blob/${FIRST_SEG}"
FIRST_BYTES="$(ctl 4 "http://127.0.0.1:7104/blob/${FIRST_SEG}" | wc -c)"
if [[ "${FIRST_BYTES}" -lt 16 ]]; then
  echo "first segment too small (${FIRST_BYTES} bytes)" >&2
  exit 1
fi
echo "    ok segment[0] bytes=${FIRST_BYTES}"

echo "    kill -9 node-2 pid=${NODE2_PID}"
kill -9 "${NODE2_PID}" 2>/dev/null || true
# Remove Node2 from cleanup PID list if still present.
NEW_PIDS=()
for pid in "${PIDS[@]}"; do
  if [[ "${pid}" == "${NODE2_PID}" ]]; then
    continue
  fi
  NEW_PIDS+=("${pid}")
done
PIDS=("${NEW_PIDS[@]}")
sleep 0.3

python3 - <<PY
import json, urllib.request
segs = json.loads('''${SEG_HASHES}''')
for i, h in enumerate(segs):
    if i == 0:
        continue  # already fetched before kill
    url = f"http://127.0.0.1:7104/blob/{h}"
    print(f"    GET {url}")
    req = urllib.request.Request(url, headers={"Authorization": "Bearer " + open("${CLUSTER}/node-4/control.token").read().strip()})
    with urllib.request.urlopen(req, timeout=30) as r:
        data = r.read()
    if len(data) < 16:
        raise SystemExit(f"segment {h} too small ({len(data)} bytes)")
    print(f"    ok segment[{i}] bytes={len(data)}")
print("    all remaining segment fetches succeeded after Node2 kill")
PY

echo "==> Phase 3 distributed transcode + failover OK"
echo "    worker=${WORKER} manifest=${MANIFEST_HASH} segments=${SEG_COUNT}"
echo "==> tearing down remaining daemon processes"
