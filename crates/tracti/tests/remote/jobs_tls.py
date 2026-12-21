"""Use the test binary's rustls adapter for raw requests and lost replies."""
import http.client
import http.server
import os
import socket
import subprocess
import threading


def wrap(network, directory, side):
    application, transport = socket.socketpair()
    with network, transport:
        application.settimeout(network.gettimeout())
        child = subprocess.Popen(
            [os.environ['FIXTURE_TLS'], '--exact', 'tls::transport', '--test-threads=4'],
            cwd=directory, stdin=network, stdout=subprocess.DEVNULL, stderr=transport,
            env=dict(os.environ, FIXTURE_TLS_SIDE=side))
        threading.Thread(target=child.wait).start()
        return application


class Connection(http.client.HTTPConnection):
    directory = None

    def connect(self):
        super().connect()
        self.sock = wrap(self.sock, self.directory, 'client')


class Server(http.server.HTTPServer):
    def get_request(self):
        network, address = super().get_request()
        return wrap(network, Connection.directory, 'server'), address
