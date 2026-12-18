// The C API has no dropped callback. Exercise the pinned engine's public
// WebSocket behavior directly, as in upstream tests/WebSocketDropped.cpp.
#include "App.h"
#include <arpa/inet.h>
#include <cassert>
#include <csignal>
#include <sys/socket.h>
#include <unistd.h>

struct Session {
    int *drops = nullptr;
    ~Session() {
        if (drops) ++*drops;
    }
};

int main() {
    signal(SIGPIPE, SIG_IGN);
    signal(SIGALRM, SIG_DFL);
    alarm(15);
    int client = socket(AF_INET, SOCK_STREAM, 0);
    int small = 4096;
    assert(setsockopt(client, SOL_SOCKET, SO_RCVBUF, &small, sizeof(small)) == 0);

    int drops = 0, closes = 0, droppedPongs = 0;
    uWS::App app;
    uWS::App::WebSocketBehavior<Session> behavior;
    behavior.maxBackpressure = 4096;
    behavior.open = [&](auto *ws) {
        ws->getUserData()->drops = &drops;
        // The peer never reads. Queue a PING and a text frame in one write.
        ws->send(std::string(16 * 1024 * 1024, 'x'));
        assert(ws->getBufferedAmount() > 4096);
        const unsigned char frames[] = {0x89, 0x81, 0, 0, 0, 0, 'p',
                                        0x81, 0x81, 0, 0, 0, 0, 'x'};
        assert(send(client, frames, sizeof(frames), 0) == sizeof(frames));
    };
    behavior.dropped = [&](auto *ws, std::string_view payload, uWS::OpCode opcode) {
        assert(!closes);
        if (opcode == uWS::CLOSE) return; // end() also attempts a send
        assert(opcode == uWS::PONG && payload == "p");
        ++droppedPongs;
        ws->end(1008);
    };
    behavior.ping = [](auto *, auto) { assert(false && "ping after end"); };
    behavior.message = [](auto *, auto, auto) { assert(false && "message after end"); };
    behavior.close = [&](auto *, int code, auto) {
        assert(code == 1008 && drops == 0);
        ++closes;
        uWS::Loop::get()->defer([&] { app.close(); });
    };
    app.ws<Session>("/*", std::move(behavior)).listen("127.0.0.1", 0, [&](auto *listener) {
        assert(listener);
        sockaddr_in address{};
        address.sin_family = AF_INET;
        address.sin_port = htons(us_socket_local_port(0, (us_socket_t *) listener));
        address.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        assert(connect(client, (sockaddr *) &address, sizeof(address)) == 0);
        std::string request = "GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n"
            "Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n";
        assert(send(client, request.data(), request.size(), 0) == (ssize_t) request.size());
    }).run();
    close(client);
    assert(droppedPongs == 1 && closes == 1 && drops == 1);
}
