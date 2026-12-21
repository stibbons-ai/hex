"""Harmless stand-ins for host control routes: a Unix socket at the path given (playing a
Herdr-like socket) and TCP listeners on 127.0.0.1 and ::1 (playing any loopback-only host
service). Writes "PORT4 PORT6" to the port file. Each accepted connection appends one line to
the log and is closed without reading."""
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
t6 = socket.socket(socket.AF_INET6)
t6.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
t6.bind(("::1", 0))
t6.listen()
with open(port_file, "w") as f:
    f.write(f"{t.getsockname()[1]} {t6.getsockname()[1]}\n")
threading.Thread(target=serve, args=(u, "unix"), daemon=True).start()
threading.Thread(target=serve, args=(t6, "tcp6"), daemon=True).start()
serve(t, "tcp4")
