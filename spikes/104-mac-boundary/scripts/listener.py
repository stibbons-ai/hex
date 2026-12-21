"""Harmless stand-ins for host control routes: a Unix socket at the path given (playing a
Herdr-like socket) and a TCP listener on 127.0.0.1 (playing any loopback-only host service).
Each accepted connection appends one line to the log and is closed without reading."""
import socket
import sys
import threading

unix_path, port_file, log = sys.argv[1:4]


def serve(sock, name):
    while True:
        conn, _ = sock.accept()
        with open(log, "a") as f:
            f.write(name + "\n")
        conn.close()


u = socket.socket(socket.AF_UNIX)
u.bind(unix_path)
u.listen()
t = socket.socket()
t.bind(("127.0.0.1", 0))
t.listen()
with open(port_file, "w") as f:
    f.write(str(t.getsockname()[1]))
threading.Thread(target=serve, args=(u, "unix"), daemon=True).start()
serve(t, "tcp")
