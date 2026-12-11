#!/usr/bin/env python3
"""Synthetic CPython loopback codec benchmark, NOT a Core/recorder acceptance test."""

import argparse
import concurrent.futures
import json
import math
import multiprocessing as mp
import os
import platform
import socket
import struct
import sys
import threading
import time

RECORD = struct.Struct("<7Q2IH4B10x64s")  # can_le_v1, 144 bytes
PAYLOAD = bytes(range(64))
HEADER = struct.Struct("<IQ")  # benchmark framing: byte count, send start ns


def encode(start, count, codec):
    if codec == "binary":
        data = bytearray(count * RECORD.size)
        for i in range(count):
            seq = start + i
            RECORD.pack_into(data, i * RECORD.size, 1, seq, seq, 1, 1, 1,
                             seq, 1, 0x123, 66, 15, 64, 2, 0, PAYLOAD)
        return data
    return json.dumps([
        dict(source=1, sequence=seq, ticks=seq, clock_domain=1,
             resolution_numerator_ns=1, resolution_denominator=1,
             timestamp_ns=seq, channel=1, can_id=0x123, extended=False,
             fd=True, brs=False, esi=False, remote=False, direction="rx",
             dlc=15, timestamp_origin="Synthetic",
             timestamp_quality="Uncorrelated", data=list(PAYLOAD))
        for seq in range(start, start + count)
    ], separators=(",", ":")).encode()


def read_exact(reader, count):
    data = reader.read(count)
    if len(data) != count:
        raise EOFError("truncated benchmark frame")
    return data


def rss_bytes():
    try:
        import resource
    except ImportError:
        return None
    value = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    return value if sys.platform == "darwin" else value * 1024


def callback(sequence, first_byte):
    return sequence + first_byte


def batch_callback(records):
    return sum(sequence + first_byte for sequence, first_byte in records)


def worker(port, codec, mode, events, batch, report):
    samples = []
    checksum = 0
    wire_bytes = 0
    began = time.process_time_ns()
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=30) as conn:
            conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            with conn.makefile("rb") as reader:
                for start in range(0, events, batch):
                    count = min(batch, events - start)
                    conn.sendall(b"N")  # one bounded in-flight page
                    length, sent = HEADER.unpack(read_exact(reader, HEADER.size))
                    data = read_exact(reader, length)
                    wire_bytes += HEADER.size + length + 1
                    if codec == "binary":
                        assert length == count * RECORD.size
                        view = memoryview(data)
                        records = ((struct.unpack_from("<Q", view, i * RECORD.size + 8)[0],
                                    view[i * RECORD.size + 80]) for i in range(count))
                    else:
                        rows = json.loads(data)
                        assert len(rows) == count
                        records = ((row["sequence"], row["data"][0]) for row in rows)
                    samples.append(time.perf_counter_ns() - sent)
                    if mode == "individual":
                        for sequence, first_byte in records:
                            checksum += callback(sequence, first_byte)
                    else:
                        checksum += batch_callback(records)
        assert checksum == events * (events - 1) // 2
        report.send((samples, wire_bytes, time.process_time_ns() - began, rss_bytes(),
                     time.perf_counter_ns()))
    finally:
        report.close()


def serve(listener, codec, events, batch, ready):
    with listener:
        conn, _ = listener.accept()
        with conn:
            conn.settimeout(30)
            conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            ready.wait(timeout=30)
            for start in range(0, events, batch):
                if conn.recv(1) != b"N":
                    raise EOFError("worker stopped before next page")
                sent = time.perf_counter_ns()
                data = encode(start, min(batch, events - start), codec)
                conn.sendall(HEADER.pack(len(data), sent))
                conn.sendall(data)


def run(codec, mode, events, batch, workers):
    ctx = mp.get_context("spawn")
    processes, reports, listeners = [], [], []
    for _ in range(workers):
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(30)
        recv, send = ctx.Pipe(duplex=False)
        process = ctx.Process(target=worker, args=(listener.getsockname()[1], codec,
                                                   mode, events, batch, send))
        process.start()
        send.close()
        processes.append(process)
        reports.append(recv)
        listeners.append(listener)
    clocks = []
    ready = threading.Barrier(workers + 1, action=lambda: clocks.extend(
        (time.perf_counter_ns(), time.process_time_ns())))
    results = []
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            futures = [pool.submit(serve, s, codec, events, batch, ready) for s in listeners]
            ready.wait(timeout=30)
            for report in reports:
                if not report.poll(35):
                    raise TimeoutError("worker report")
                results.append(report.recv())
            for future in futures:
                future.result()
        wall = (max(r[4] for r in results) - clocks[0]) / 1e9
        host_cpu = (time.process_time_ns() - clocks[1]) / 1e9
        for process in processes:
            process.join(5)
            if process.exitcode != 0:
                raise RuntimeError(f"worker exit: {process.exitcode}")
    finally:
        for report in reports:
            report.close()
        for listener in listeners:
            listener.close()
        for process in processes:
            if process.is_alive():
                process.kill()
            process.join()
    latency = sorted(sample for result in results for sample in result[0])
    def percentile(q):
        return latency[max(0, math.ceil(len(latency) * q) - 1)] / 1000
    return dict(codec=codec, callback=mode, batch=batch, workers=workers,
                events=events * workers, throughput_events_s=round(events * workers / wall),
                wall_s=wall, host_cpu_s=host_cpu,
                worker_cpu_s=sum(r[2] for r in results) / 1e9,
                host_peak_rss_bytes=rss_bytes(), worker_peak_rss_bytes=[r[3] for r in results],
                wire_bytes=sum(r[1] for r in results),
                page_latency_us=dict(p50=percentile(.5), p95=percentile(.95),
                                     p99=percentile(.99), max=percentile(1)),
                max_in_flight_pages_per_worker=1, checksum_verified=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--events", type=int, default=8192, help="events per worker")
    parser.add_argument("--batches", type=int, nargs="+", default=[1, 16, 32, 128])
    parser.add_argument("--workers", type=int, nargs="+", default=[1, 2])
    args = parser.parse_args()
    if not 1 <= args.events <= 1_000_000 or any(not 1 <= b <= 128 for b in args.batches) \
            or any(not 1 <= w <= 8 for w in args.workers):
        parser.error("events 1..1000000, batches 1..128, workers 1..8")
    print(json.dumps(dict(kind="synthetic_codec_loopback", python=sys.version,
                          platform=platform.platform(), machine=platform.machine(),
                          logical_cpus=os.cpu_count(),
                          results=[run(codec, mode, args.events, batch, workers)
                                   for workers in args.workers for batch in args.batches
                                   for codec in ("json", "binary")
                                   if codec != "json" or batch <= 32
                                   for mode in ("individual", "batch")])), flush=True)


if __name__ == "__main__":
    main()
