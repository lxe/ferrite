/* TTY ioctls on /dev/console (and /dev/tty when there is a controlling
 * terminal): isatty, TCGETS/TCSETS round trips, termios flags, window size,
 * FIONREAD, TIOCGPGRP/TIOCSPGRP/TIOCSCTTY via setsid, ENOTTY on non-ttys. */
#include "common.h"
#include <fcntl.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <termios.h>

int main(void) {
    printf("stdin isatty %d (runner gives /dev/null)\n", isatty(0));
    errno = 0;
    isatty(0);
    printf("isatty errno on /dev/null %s\n", errname(errno));
    int fd = open("/dev/console", O_RDWR | O_NOCTTY);
    CHECK("open /dev/console", fd >= 0);
    printf("console isatty %d\n", isatty(fd));
    char *name = ttyname(fd);
    printf("ttyname non-null %d\n", name != NULL);

    struct termios t, t2;
    SYS("TCGETS", tcgetattr(fd, &t));
    struct termios orig = t;
    /* Set a known state and read it back */
    t.c_iflag = ICRNL | IXON;
    t.c_oflag = OPOST | ONLCR;
    t.c_lflag = ISIG | ICANON | ECHO | ECHOE | ECHOK | IEXTEN;
    t.c_cc[VMIN] = 1; t.c_cc[VTIME] = 0;
    t.c_cc[VINTR] = 3; t.c_cc[VERASE] = 127;
    SYS("TCSETS", tcsetattr(fd, TCSANOW, &t));
    tcgetattr(fd, &t2);
    printf("roundtrip iflag %d oflag %d lflag %d vmin %d vintr %d verase %d\n", t2.c_iflag == t.c_iflag, t2.c_oflag == t.c_oflag,
           t2.c_lflag == t.c_lflag, t2.c_cc[VMIN], t2.c_cc[VINTR], t2.c_cc[VERASE]);
    /* raw mode */
    cfmakeraw(&t);
    SYS("set raw TCSADRAIN", tcsetattr(fd, TCSADRAIN, &t));
    tcgetattr(fd, &t2);
    printf("raw: icanon %d echo %d isig %d opost %d cs8 %d\n", (t2.c_lflag & ICANON) != 0, (t2.c_lflag & ECHO) != 0,
           (t2.c_lflag & ISIG) != 0, (t2.c_oflag & OPOST) != 0, (t2.c_cflag & CSIZE) == CS8);
    SYS("TCSAFLUSH", tcsetattr(fd, TCSAFLUSH, &orig));
    tcgetattr(fd, &t2);
    printf("restored lflag %d\n", t2.c_lflag == orig.c_lflag);
    SYS("tcsetattr bad action", tcsetattr(fd, 99, &t));
    /* speed */
    speed_t sp = cfgetospeed(&t2);
    printf("ospeed nonzero %d\n", sp != 0);
    /* window size */
    struct winsize ws = {.ws_row = 33, .ws_col = 101}, ws2;
    SYS("TIOCSWINSZ", ioctl(fd, TIOCSWINSZ, &ws));
    memset(&ws2, 0, sizeof ws2);
    SYS("TIOCGWINSZ", ioctl(fd, TIOCGWINSZ, &ws2));
    printf("winsize %dx%d\n", ws2.ws_row, ws2.ws_col);
    int n = -1;
    SYS("FIONREAD", ioctl(fd, FIONREAD, &n));
    printf("FIONREAD >=0 %d\n", n >= 0);
    SYS("tcflush", tcflush(fd, TCIFLUSH));
    SYS("tcdrain", tcdrain(fd));
    SYS("tcflow TCOON", tcflow(fd, TCOON));
    SYS("bad ioctl", ioctl(fd, 0x5401ff, 0));
    /* writes go through */
    SYSV("write console", write(fd, "", 0));

    /* non-tty fds */
    int nul = open("/dev/null", O_RDWR);
    SYS("TCGETS /dev/null", ioctl(nul, TCGETS, &t));
    SYS("TIOCGWINSZ /dev/null", ioctl(nul, TIOCGWINSZ, &ws));
    int p[2]; pipe(p);
    SYS("TCGETS pipe", ioctl(p[0], TCGETS, &t));
    int f = open("/tmp/tty_reg", O_CREAT | O_RDWR, 0644);
    SYS("TCGETS file", ioctl(f, TCGETS, &t));
    SYS("ioctl bad fd", ioctl(999, TCGETS, &t));

    /* controlling terminal: new session, TIOCSCTTY, process group control */
    pid_t c = fork();
    if (c == 0) {
        setsid();
        int o = open("/dev/tty", O_RDWR);
        printf("no ctty: open /dev/tty %s\n", o < 0 ? errname(errno) : "OK");
        int cfd = open("/dev/console", O_RDWR | O_NOCTTY);
        int r = ioctl(cfd, TIOCSCTTY, 0);
        printf("TIOCSCTTY %s\n", r < 0 ? errname(errno) : "OK");
        if (r == 0) {
            pid_t pg = -1;
            ioctl(cfd, TIOCGPGRP, &pg);
            printf("TIOCGPGRP == my pgrp %d\n", pg == getpgrp());
            printf("tcgetpgrp == my pgrp %d\n", tcgetpgrp(cfd) == getpgrp());
            pid_t sid = -1;
            ioctl(cfd, TIOCGSID, &sid);
            printf("TIOCGSID == my sid %d\n", sid == getsid(0));
            o = open("/dev/tty", O_RDWR);
            printf("open /dev/tty with ctty %s\n", o < 0 ? errname(errno) : "OK");
            setpgid(0, 0);
            pid_t gc = fork();
            if (gc == 0) {
                setpgid(0, 0);
                printf("bg tcsetpgrp to self: %s\n", tcsetpgrp(cfd, getpgrp()) < 0 ? errname(errno) : "OK");
                _exit(0);
            }
            int st;
            waitpid(gc, &st, WUNTRACED);
            printf("bg child stopped by SIGTTOU %d exited %d\n", WIFSTOPPED(st) && WSTOPSIG(st) == SIGTTOU, WIFEXITED(st));
            if (WIFSTOPPED(st)) { kill(gc, SIGKILL); waitpid(gc, &st, 0); }
            printf("tcsetpgrp bad pgrp: %s\n", tcsetpgrp(cfd, 999999) < 0 ? errname(errno) : "OK");
            ioctl(cfd, TIOCNOTTY);
        }
        _exit(0);
    }
    waitpid(c, NULL, 0);
    tcsetattr(fd, TCSANOW, &orig);
    return 0;
}
