#!/usr/bin/env python3
# Stands in for gvproxy: logs the API token it was started with, then accepts
# two port forwards on the API socket and exits.
import os
import socket
import stat
import sys

flags = dict(zip(sys.argv[1::2], sys.argv[2::2]))
token_file = flags["-api-token-file"]
with open(token_file) as token:
    print(f"{stat.S_IMODE(os.stat(token_file).st_mode):o}", token.read(), flush=True)
with socket.socket(socket.AF_UNIX) as listener:
    listener.bind(flags["-listen"].removeprefix("unix://"))
    listener.listen()
    for _ in range(2):
        connection, _ = listener.accept()
        with connection:
            print(connection.recv(4096).decode().split("\r\n")[-1], flush=True)
            connection.sendall(b"HTTP/1.1 200 OK\r\n\r\n")
