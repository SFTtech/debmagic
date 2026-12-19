#!/usr/bin/env python3
"""Thin container-side relay for `debmagic test --controller-location=isolated`.

All autopkgtest virt protocol state lives on the host in Rust (`VirtSession`).
This relay only forwards protocol lines over the Unix socket and handles the
three kernel-boundary operations that must happen inside the controller's own
namespace: `exec`/`shell` (`SCM_RIGHTS` fd-passing) and `copydown`/`copyup`
(zero-storage streaming tar over the socket).
"""

import argparse
import array
import json
import os
import socket
import subprocess
import sys
import tarfile
import urllib.parse
from contextlib import contextmanager
from typing import BinaryIO, Iterator


class BufferedSocket:
    """Line-buffered reader paired with a raw Unix socket.

    Reads into a userspace buffer instead of 1-byte syscalls, while preserving
    unread bytes for handoff to `tarfile` / streaming reads after a header line.
    """

    def __init__(self, sock: socket.socket) -> None:
        self.sock = sock
        self._buf = bytearray()

    def readline(self) -> str:
        while True:
            nl = self._buf.find(b"\n")
            if nl >= 0:
                line = bytes(self._buf[:nl])
                del self._buf[: nl + 1]
                return line.decode("utf-8")
            chunk = self.sock.recv(8192)
            if not chunk:
                line = bytes(self._buf)
                self._buf.clear()
                return line.decode("utf-8")
            self._buf.extend(chunk)

    def read_chunks(self, size: int = 65536) -> Iterator[bytes]:
        if self._buf:
            yield bytes(self._buf)
            self._buf.clear()
        while chunk := self.sock.recv(size):
            yield chunk

    def as_reader(self) -> BinaryIO:
        # Expose any already-buffered bytes followed by the rest of the socket.
        prefix = bytes(self._buf)
        self._buf.clear()
        raw = self.sock.makefile("rb")
        if not prefix:
            return raw

        class _PrefixedReader:
            def __init__(self) -> None:
                self._pos = 0

            def read(self, n: int = -1) -> bytes:
                if self._pos < len(prefix):
                    if n is None or n < 0:
                        rem = prefix[self._pos :]
                        self._pos = len(prefix)
                        return rem + raw.read()
                    end = min(len(prefix), self._pos + n)
                    head = prefix[self._pos : end]
                    self._pos = end
                    if len(head) == n:
                        return head
                    return head + raw.read(n - len(head))
                return raw.read(n)

            def close(self) -> None:
                raw.close()

            def __enter__(self):
                return self

            def __exit__(self, *args):
                self.close()

        return _PrefixedReader()  # type: ignore[return-value]


@contextmanager
def connect(sock_path: str, req: dict, expect: str = "ok") -> Iterator[tuple[BufferedSocket, dict]]:
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as raw:
        raw.connect(sock_path)
        raw.sendall((json.dumps(req) + "\n").encode("utf-8"))
        conn = BufferedSocket(raw)
        resp = json.loads(conn.readline())
        if resp.get("status") != expect:
            raise RuntimeError(resp.get("message", f"controller error: {resp}"))
        yield conn, resp


def run_fd_op(sock_path: str, req: dict, fds: list[int]) -> int:
    with connect(sock_path, req) as (conn, _):
        conn.sock.sendmsg([b"F"], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", fds))])
        resp = json.loads(conn.readline())
        if resp.get("status") == "exit":
            code = int(resp["code"])
            return 253 if code == 255 else code
        raise RuntimeError(resp.get("message", f"exec failed: {resp}"))


def push_tar(sock_path: str, src: str, dst: str, is_dir: bool | None) -> None:
    src_n, dst_n = src.rstrip("/") or "/", dst.rstrip("/") or "/"
    if is_dir is None:
        is_dir = os.path.isdir(src_n) and not os.path.islink(src_n)
    with connect(sock_path, {"op": "push_tar", "remote": dst_n, "is_dir": is_dir}) as (conn, _):
        if is_dir:
            proc = subprocess.Popen(["tar", "-cf", "-", "-C", src_n, "."], stdout=subprocess.PIPE)
            assert proc.stdout is not None
            while chunk := proc.stdout.read(65536):
                conn.sock.sendall(chunk)
            if proc.wait() != 0:
                raise RuntimeError(f"tar archiving '{src}' failed")
        else:
            with conn.sock.makefile("wb") as w:
                with tarfile.open(fileobj=w, mode="w|") as tf:
                    tf.add(src_n, arcname=os.path.basename(dst_n), recursive=False)
        conn.sock.shutdown(socket.SHUT_WR)
        resp = json.loads(conn.readline())
        if resp.get("status") != "ok":
            raise RuntimeError(resp.get("message", f"push_tar failed: {resp}"))


def pull_tar(sock_path: str, src: str, dst: str, is_dir: bool | None) -> None:
    src_n, dst_n = src.rstrip("/") or "/", dst.rstrip("/") or "/"
    req: dict[str, object] = {"op": "pull_tar", "remote": src_n}
    if is_dir is not None:
        req["is_dir"] = is_dir
    with connect(sock_path, req, expect="stream") as (conn, resp):
        resolved_is_dir = bool(resp.get("is_dir", is_dir or False))
        if resolved_is_dir:
            os.makedirs(dst_n, exist_ok=True)
            proc = subprocess.Popen(["tar", "-xf", "-", "--no-same-owner", "-C", dst_n], stdin=subprocess.PIPE)
            assert proc.stdin is not None
            for chunk in conn.read_chunks():
                proc.stdin.write(chunk)
            proc.stdin.close()
            if proc.wait() != 0:
                raise RuntimeError(f"tar extraction into '{dst}' failed")
        else:
            if parent := os.path.dirname(dst_n):
                os.makedirs(parent, exist_ok=True)
            with conn.as_reader() as r:
                with tarfile.open(fileobj=r, mode="r|*") as tf:
                    member = tf.next()
                    if member is None:
                        raise RuntimeError(f"empty tar stream for {src}")
                    if member.issym():
                        if os.path.lexists(dst_n):
                            os.unlink(dst_n)
                        os.symlink(member.linkname, dst_n)
                    else:
                        extracted = tf.extractfile(member)
                        assert extracted is not None
                        with open(dst_n, "wb") as out:
                            while chunk := extracted.read(65536):
                                out.write(chunk)
                        os.chmod(dst_n, member.mode & 0o7777)
                # Drain trailing tar EOF padding so the host writer never hits EPIPE.
                while r.read(65536):
                    pass


def parse_args(argv: list[str]) -> argparse.Namespace:
    if argv and argv[0] == "exec":
        parser = argparse.ArgumentParser(prog="virt-relay.py exec")
        parser.add_argument("socket", help="Path to the host environment controller Unix socket")
        parser.add_argument("command", nargs=argparse.REMAINDER, help="Command and arguments to execute")
        ns = parser.parse_args(argv[1:])
        if not ns.command:
            parser.error("exec requires a command")
        ns.mode = "exec"
        return ns

    parser = argparse.ArgumentParser(prog="virt-relay.py")
    parser.add_argument("--socket", required=True, help="Path to the host environment controller Unix socket")
    parser.add_argument("--preserve-on-close", action="store_true", help="Do not revert/destroy testbed on close")
    parser.add_argument("--capability", action="append", default=[], help="Extra autopkgtest capability (repeatable)")
    ns = parser.parse_args(argv)
    ns.mode = "serve"
    return ns


def main(argv: list[str] | None = None) -> int:
    ns = parse_args(sys.argv[1:] if argv is None else argv)
    if ns.mode == "exec":
        return run_fd_op(ns.socket, {"op": "exec", "cmd": ns.command}, [0, 1, 2])

    req = {
        "op": "virt_session",
        "preserve_on_close": ns.preserve_on_close,
        "extra_capabilities": ns.capability,
        "exec_prefix": [os.path.abspath(__file__), "exec", ns.socket],
    }
    with connect(ns.socket, req) as (conn, _):
        sys.stdout.write(conn.readline() + "\n")
        sys.stdout.flush()
        for raw in sys.stdin:
            parts = raw.strip().split()
            if not parts:
                continue
            cmd, args = parts[0], [urllib.parse.unquote(a) for a in parts[1:]]
            if cmd == "copydown":
                is_dir = True if (args[0].endswith("/") and args[1].endswith("/")) else None
                push_tar(ns.socket, args[0], args[1], is_dir)
                sys.stdout.write("ok\n")
                sys.stdout.flush()
            elif cmd == "copyup":
                is_dir = True if (args[0].endswith("/") and args[1].endswith("/")) else None
                pull_tar(ns.socket, args[0], args[1], is_dir)
                sys.stdout.write("ok\n")
                sys.stdout.flush()
            elif cmd == "shell":
                shell_env = list(args[1:])
                if not any(e.startswith("TERM=") for e in shell_env) and "TERM" in os.environ:
                    shell_env.append(f"TERM={os.environ['TERM']}")
                try:
                    tty = os.open("/dev/tty", os.O_RDWR)
                    fds = [tty, tty, tty]
                except OSError:
                    tty, fds = -1, [0, 2, 2]
                try:
                    run_fd_op(ns.socket, {"op": "shell", "cwd": args[0] if args else None, "env": shell_env}, fds)
                finally:
                    if tty >= 0:
                        os.close(tty)
                sys.stdout.write("ok\n")
                sys.stdout.flush()
            elif cmd == "quit":
                conn.sock.sendall(b"quit\n")
                conn.sock.shutdown(socket.SHUT_WR)
                # Wait for the host VirtSession to finish cleanup (e.g.
                # snapshot restore/delete) before exiting.
                conn.readline()
                return 0
            else:
                conn.sock.sendall((raw.rstrip("\r\n") + "\n").encode("utf-8"))
                reply = conn.readline()
                if not reply:
                    raise RuntimeError(f"controller closed connection during '{cmd}'")
                sys.stdout.write(reply + "\n")
                sys.stdout.flush()
    return 0


if __name__ == "__main__":
    sys.exit(main())
