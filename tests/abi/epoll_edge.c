// epoll: edge vs level triggering, close semantics, EPOLLONESHOT.
#include <stdio.h>
#include <unistd.h>
#include <errno.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
static int ev(int ep) { struct epoll_event e[8]; int n = epoll_wait(ep, e, 8, 0); return n; }
static unsigned evmask(int ep) { struct epoll_event e; int n = epoll_wait(ep, &e, 1, 0); return n > 0 ? e.events : 0; }
int main(void) {
    int p[2]; pipe(p);
    int et = epoll_create1(0), lt = epoll_create1(0);
    struct epoll_event e = { .events = EPOLLIN | EPOLLET, .data.fd = p[0] };
    epoll_ctl(et, EPOLL_CTL_ADD, p[0], &e);
    e.events = EPOLLIN; epoll_ctl(lt, EPOLL_CTL_ADD, p[0], &e);
    printf("empty: et=%d lt=%d\n", ev(et), ev(lt));
    write(p[1], "a", 1);
    printf("1 byte: et=%d et-again=%d lt=%d lt-again=%d\n", ev(et), ev(et), ev(lt), ev(lt));
    write(p[1], "b", 1);
    printf("2nd byte unread: et=%d et-again=%d\n", ev(et), ev(et));
    char b[8]; read(p[0], b, 8);
    printf("drained: et=%d lt=%d\n", ev(et), ev(lt));
    // writer closes: reader sees EPOLLHUP even when the epoll set also watched the write end
    int ep2 = epoll_create1(0);
    struct epoll_event w = { .events = EPOLLOUT, .data.fd = p[1] };
    epoll_ctl(ep2, EPOLL_CTL_ADD, p[1], &w);
    close(p[1]);
    printf("after writer close: lt mask=%#x\n", evmask(lt));
    char c; printf("read after close: %zd\n", read(p[0], &c, 1));
    printf("ep2 after its only fd closed: %d\n", ev(ep2));
    // oneshot
    int efd = eventfd(1, 0);
    struct epoll_event o = { .events = EPOLLIN | EPOLLONESHOT, .data.fd = efd };
    int ep3 = epoll_create1(0);
    epoll_ctl(ep3, EPOLL_CTL_ADD, efd, &o);
    printf("oneshot: %d then %d\n", ev(ep3), ev(ep3));
    epoll_ctl(ep3, EPOLL_CTL_MOD, efd, &o);
    printf("oneshot rearmed: %d\n", ev(ep3));
    // edge-triggered eventfd: each write is a new edge
    int ep4 = epoll_create1(0), efd2 = eventfd(0, 0);
    struct epoll_event q = { .events = EPOLLIN | EPOLLET, .data.fd = efd2 };
    epoll_ctl(ep4, EPOLL_CTL_ADD, efd2, &q);
    unsigned long one = 1;
    write(efd2, &one, 8); printf("eventfd et: %d %d\n", ev(ep4), ev(ep4));
    write(efd2, &one, 8); printf("eventfd et 2nd write: %d\n", ev(ep4));
    return 0;
}
