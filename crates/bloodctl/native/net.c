#include "common.h"
#ifdef _WIN32
#include <winsock2.h>
#ifndef SIO_UDP_CONNRESET
#define SIO_UDP_CONNRESET _WSAIOW(IOC_VENDOR, 12)
#endif
#include <ws2tcpip.h>
#include <mstcpip.h>
typedef SOCKET sock;
#define POLL WSAPoll
#define CLOSE closesocket
#else
#include <arpa/inet.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <sys/socket.h>
#include <unistd.h>
typedef int sock;
#define POLL poll
#define CLOSE close
#endif

uint64_t bc_udp_open(uint32_t ip, uint32_t port) {
    sock s = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    if (s == (sock)-1) return 0;
    int size = 4 << 20;
    setsockopt(s, SOL_SOCKET, SO_RCVBUF, (const char *)&size, sizeof size);
    setsockopt(s, SOL_SOCKET, SO_SNDBUF, (const char *)&size, sizeof size);
#ifdef _WIN32
    // Without this, a vanished peer makes the next receive fail.
    BOOL off = FALSE;
    DWORD got;
    WSAIoctl(s, SIO_UDP_CONNRESET, &off, sizeof off, NULL, 0, &got, NULL, NULL);
    u_long on = 1;
    ioctlsocket(s, FIONBIO, &on);
#else
    fcntl(s, F_SETFL, O_NONBLOCK);
#endif
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons((uint16_t)port), .sin_addr.s_addr = htonl(ip)};
    if (bind(s, (struct sockaddr *)&a, sizeof a)) {
        CLOSE(s);
        return 0;
    }
    return (uint64_t)s + 1;
}

int64_t bc_udp_recv(uint64_t h, uint32_t timeout_ms, uint8_t *out, size_t cap, uint64_t *from, size_t n) {
    sock s = (sock)(h - 1);
    struct sockaddr_in a;
    socklen_t len = sizeof a;
    int got = (int)recvfrom(s, (char *)out, (int)cap, 0, (struct sockaddr *)&a, &len);
    if (got < 0 && timeout_ms) {
        struct pollfd p = {.fd = s, .events = POLLIN};
        if (POLL(&p, 1, (int)timeout_ms) <= 0) return -1;
        len = sizeof a;
        got = (int)recvfrom(s, (char *)out, (int)cap, 0, (struct sockaddr *)&a, &len);
    }
    if (got < 0) return -1;
    if (n) from[0] = (uint64_t)ntohl(a.sin_addr.s_addr) << 16 | ntohs(a.sin_port);
    return got;
}

int64_t bc_udp_send(uint64_t h, uint64_t to, const uint8_t *data, size_t len) {
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons((uint16_t)to), .sin_addr.s_addr = htonl((uint32_t)(to >> 16))};
    return sendto((sock)(h - 1), (const char *)data, (int)len, 0, (struct sockaddr *)&a, sizeof a);
}

void bc_udp_close(uint64_t h) {
    if (h) CLOSE((sock)(h - 1));
}
