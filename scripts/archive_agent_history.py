#!/usr/bin/env python3
"""Losslessly archive Redis lifecycle list prefixes; retain recent hot history.

Default is read-only inventory. --apply writes, fsyncs, reopens and verifies each
compressed archive before an atomic exact-prefix comparison and LTRIM. Original
records remain in Redis on any archive or comparison failure. Archive directory
must be on persistent storage; keep it backed up separately from Redis.
"""
from __future__ import annotations

import argparse
import base64
import gzip
import hashlib
import json
import os
import shutil
import subprocess
import sys
import time
import uuid
from pathlib import Path

import redis

PREFIX = "lcu:agent_history:v1:"
MIN_FREE_BYTES = 5 * 1024**3
CAS_TRIM = """
local n = tonumber(ARGV[1])
if redis.call('LLEN', KEYS[1]) < n + tonumber(ARGV[3]) then return 0 end
local rows = redis.call('LRANGE', KEYS[1], 0, n - 1)
if #rows ~= n then return 0 end
local framed = {}
for _, row in ipairs(rows) do
  framed[#framed+1] = tostring(string.len(row)) .. ':' .. row
end
if redis.sha1hex(table.concat(framed)) ~= ARGV[2] then return 0 end
redis.call('LTRIM', KEYS[1], n, -1)
return n
"""


def digest_rows(rows, algorithm="sha256"):
    digest = hashlib.new(algorithm)
    for row in rows:
        digest.update(str(len(row)).encode("ascii") + b":" + row)
    return digest.hexdigest()


def read_archive(path):
    with gzip.open(path, "rt", encoding="utf-8") as handle:
        header = json.loads(handle.readline())
        rows = [base64.b64decode(line, validate=True) for line in (x.strip() for x in handle) if line]
    if header.get("count") != len(rows) or header.get("sha256") != digest_rows(rows):
        raise ValueError("archive checksum mismatch")
    return header, rows


def persist_archive(directory, key, rows):
    directory.mkdir(parents=True, exist_ok=True, mode=0o700)
    if shutil.disk_usage(directory).free < MIN_FREE_BYTES:
        raise RuntimeError("archive disk free space below 5 GiB")
    key_text = key.decode("utf-8") if isinstance(key, bytes) else key
    stamp = int(time.time() * 1000)
    name = f"{hashlib.sha256(key_text.encode()).hexdigest()[:16]}-{stamp}-{uuid.uuid4().hex[:12]}.ndjson.gz"
    dest = directory / name
    temp = directory / (name + ".tmp")
    header = {"schema": 1, "key": key_text, "count": len(rows), "sha256": digest_rows(rows), "archived_at_ms": stamp}
    try:
        fd = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "wb") as raw:
            with gzip.GzipFile(fileobj=raw, mode="wb", compresslevel=5) as out:
                out.write(json.dumps(header, separators=(",", ":")).encode() + b"\n")
                for row in rows:
                    out.write(base64.b64encode(row) + b"\n")
            raw.flush()
            os.fsync(raw.fileno())
        actual, restored = read_archive(temp)
        if actual != header or restored != rows:
            raise ValueError("archive round-trip mismatch")
        os.replace(temp, dest)
        dirfd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(dirfd)
        finally:
            os.close(dirfd)
        return dest
    finally:
        if temp.exists():
            temp.unlink()


def run(client, directory, retain, batch, apply, max_records=0, max_seconds=0):
    started = time.monotonic()
    keys = []
    for key in client.scan_iter(match=PREFIX + "*", count=128):
        count = client.llen(key)
        if count > retain:
            keys.append((count, key))
    keys.sort(reverse=True)
    planned = sum(count - retain for count, _ in keys)
    print(f"eligible_keys={len(keys)} archive_candidates={planned} retain_per_user={retain} apply={apply}", flush=True)
    if not apply:
        return 0
    trim = client.register_script(CAS_TRIM)
    archived = trimmed = compressed_bytes = 0
    for _, key in keys:
        while True:
            if (max_records and trimmed >= max_records) or (max_seconds and time.monotonic() - started >= max_seconds):
                break
            n = min(batch, max(0, client.llen(key) - retain))
            if max_records:
                n = min(n, max_records - trimmed)
            if n <= 0:
                break
            rows = client.lrange(key, 0, n - 1)
            if len(rows) != n:
                break
            dest = persist_archive(directory, key, rows)
            archived += len(rows)
            compressed_bytes += dest.stat().st_size
            actual = int(trim(keys=[key], args=[n, digest_rows(rows, "sha1"), retain]))
            if actual != n:
                print("concurrent prefix change; verified copy retained, no trim for this batch", file=sys.stderr, flush=True)
                break
            trimmed += actual
            time.sleep(0.005)
        if (max_records and trimmed >= max_records) or (max_seconds and time.monotonic() - started >= max_seconds):
            break
    print(f"verified_records={archived} trimmed_records={trimmed} archive_bytes={compressed_bytes} elapsed_sec={time.monotonic()-started:.2f}", flush=True)
    return trimmed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive-dir", type=Path, required=True)
    parser.add_argument("--retain", type=int, default=10000)
    parser.add_argument("--batch", type=int, default=4096)
    parser.add_argument("--max-records", type=int, default=0)
    parser.add_argument("--max-seconds", type=float, default=0)
    parser.add_argument("--apply", action="store_true")
    parser.add_argument("--unix-socket")
    parser.add_argument("--docker-redis-prefix", help="Host maintenance only: require exactly one running Redis container with this name prefix")
    args = parser.parse_args()
    if args.retain < 1000 or not 1 <= args.batch <= 4096 or args.max_records < 0 or args.max_seconds < 0:
        parser.error("retain must be >= 1000; batch 1..4096; limits nonnegative")
    if args.unix_socket:
        client = redis.Redis(unix_socket_path=args.unix_socket, socket_timeout=10)
    elif args.docker_redis_prefix:
        names = subprocess.check_output(["docker", "ps", "--format", "{{.Names}}"], text=True).splitlines()
        matches = [name for name in names if name.startswith(args.docker_redis_prefix)]
        if len(matches) != 1:
            parser.error("expected exactly one matching running Redis container")
        info = json.loads(subprocess.check_output(["docker", "inspect", matches[0]]))[0]
        env = dict(value.split("=", 1) for value in info["Config"]["Env"] if "=" in value)
        addresses = [net["IPAddress"] for net in info["NetworkSettings"]["Networks"].values() if net.get("IPAddress")]
        if not addresses or not env.get("REDIS_PASSWORD"):
            parser.error("container Redis address or credential not configured")
        client = redis.Redis(host=addresses[0], password=env["REDIS_PASSWORD"], socket_timeout=10, decode_responses=False)
    elif os.environ.get("REDIS_URL"):
        client = redis.Redis.from_url(os.environ["REDIS_URL"], decode_responses=False, socket_timeout=10)
    else:
        parser.error("REDIS_URL, --unix-socket or --docker-redis-prefix required")
    run(client, args.archive_dir, args.retain, args.batch, args.apply, args.max_records, args.max_seconds)


if __name__ == "__main__":
    main()
