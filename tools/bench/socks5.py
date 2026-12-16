"""Minimal SOCKS5 CONNECT proxy (no auth) for smoke tests.

    python3 -I socks5.py 127.0.0.1:21080 /tmp/socks5.log

Logs one line per CONNECT ("connect host:port"), so a test can count the
connections that went through it. Not for anything but loopback tests.
"""

import ipaddress
import socket
import struct
import sys
import threading


def pipe(source, sink):
    try:
        while data := source.recv(65536):
            sink.sendall(data)
    except OSError:
        pass
    finally:
        for sock in (source, sink):
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass


def exact(sock, n):
    data = b""
    while len(data) < n:
        chunk = sock.recv(n - len(data))
        if not chunk:
            raise OSError("closed")
        data += chunk
    return data


def serve(client, log):
    try:
        _, methods = exact(client, 2)
        exact(client, methods)
        client.sendall(b"\x05\x00")
        _, command, _, kind = exact(client, 4)
        if kind == 1:
            host = str(ipaddress.IPv4Address(exact(client, 4)))
        elif kind == 4:
            host = str(ipaddress.IPv6Address(exact(client, 16)))
        else:
            host = exact(client, exact(client, 1)[0]).decode()
        (port,) = struct.unpack("!H", exact(client, 2))
        if command != 1:
            client.sendall(b"\x05\x07\x00\x01" + bytes(6))
            return
        upstream = socket.create_connection((host, port), timeout=10)
        upstream.settimeout(None)
        with open(log, "a") as out:
            out.write(f"connect {host}:{port}\n")
        client.sendall(b"\x05\x00\x00\x01" + bytes(6))
        threading.Thread(target=pipe, args=(upstream, client), daemon=True).start()
        pipe(client, upstream)
    except OSError:
        client.close()


def main():
    host, port = sys.argv[1].rsplit(":", 1)
    listener = socket.create_server((host, int(port)))
    while True:
        client, _ = listener.accept()
        threading.Thread(target=serve, args=(client, sys.argv[2]), daemon=True).start()


if __name__ == "__main__":
    main()
