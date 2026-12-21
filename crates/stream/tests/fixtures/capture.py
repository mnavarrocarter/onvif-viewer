"""Records the RTP packets sent to a UDP port into a fixture file.

Usage: capture.py PORT OUTPUT SECONDS_OF_SILENCE

Each packet is stored as a 16-bit big-endian length followed by the packet
itself, exactly as it arrived. Stops after the sender has been quiet for the
given number of seconds.
"""
import socket
import struct
import sys

port, output, quiet = int(sys.argv[1]), sys.argv[2], float(sys.argv[3])
sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4 * 1024 * 1024)
sock.bind(("127.0.0.1", port))
print("ready", flush=True)
sock.settimeout(30)
count = 0
with open(output, "wb") as out:
    while True:
        try:
            packet = sock.recv(65535)
        except socket.timeout:
            break
        sock.settimeout(quiet)
        out.write(struct.pack(">H", len(packet)) + packet)
        count += 1
print(count, "packets", file=sys.stderr)
