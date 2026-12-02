#!/usr/bin/env python3
"""A UDP relay that delays (and drops) packets both ways, for one client: what a long or lossy
path does to glidecast, without root (netem needs it outside a network namespace).

    udp-delay.py LISTEN_HOST:PORT TARGET_HOST:PORT DELAY_MS [LOSS_PERCENT]

DELAY_MS is added each way (the round trip grows by twice that)."""
import asyncio, random, sys

def addr(s):
    h, p = s.rsplit(':', 1)
    return h, int(p)

listen, target = addr(sys.argv[1]), addr(sys.argv[2])
delay = float(sys.argv[3]) / 1000
loss = float(sys.argv[4]) / 100 if len(sys.argv) > 4 else 0.0

class Up(asyncio.DatagramProtocol):
    """Towards the server, from one socket per client."""
    def __init__(self, down, client):
        self.down, self.client = down, client
    def connection_made(self, t):
        self.t = t
    def datagram_received(self, data, _):
        if random.random() >= loss:
            loop.call_later(delay, self.down.t.sendto, data, self.client)

class Down(asyncio.DatagramProtocol):
    def __init__(self):
        self.up = {}
    def connection_made(self, t):
        self.t = t
    def datagram_received(self, data, client):
        if client not in self.up:
            self.up[client] = None
            async def make():
                _, p = await loop.create_datagram_endpoint(lambda: Up(self, client), remote_addr=target)
                self.up[client] = p
            loop.create_task(make())
        if random.random() >= loss:
            loop.call_later(delay, self.send_up, client, data)
    def send_up(self, client, data):
        p = self.up.get(client)
        if p is not None:
            p.t.sendto(data)
        else:
            loop.call_later(0.001, self.send_up, client, data)

loop = asyncio.new_event_loop()
loop.run_until_complete(loop.create_datagram_endpoint(Down, local_addr=listen))
loop.run_forever()
