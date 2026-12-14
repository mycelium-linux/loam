/*
 * Canvas Sunshine uinput -> Xorg XTest bridge.
 *
 * The isolated :94 Xorg runs with AutoAddDevices=false so Sunshine's virtual
 * keyboard/mouse uinput devices are intentionally not hot-plugged into the X
 * server. This bridge gives only the exact Sunshine "Keyboard passthrough" and
 * "Mouse passthrough" devices a path into the existing X session through XTEST,
 * without restarting Xorg, Steam, or the active stream.
 *
 * It never opens a physical input device: discovery matches the exact device
 * names created by Sunshine's uinput backend. Run it as ajmwagar with
 * SupplementaryGroups=sunshine-input and a read-only device policy.
 *
 * Build:
 *   cc -O2 -Wall -Wextra -o canvas-sunshine-uinput-bridge \
 *      xorg-sunshine-uinput-bridge.c -lX11 -ldl
 */
#define _GNU_SOURCE
#include <X11/Xlib.h>
#include <X11/keysym.h>
#include <X11/XF86keysym.h>
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <glob.h>
#include <limits.h>
#include <linux/input.h>
#include <linux/input-event-codes.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <unistd.h>

#define MAX_DEVICES 32
#define RESCAN_MS 1000

struct device {
    int fd;
    char path[PATH_MAX];
    char name[256];
    bool absolute;
    int abs_x_min, abs_x_max;
    int abs_y_min, abs_y_max;
};

static volatile sig_atomic_t stop;
static Display *dpy;
static int screen_width;
static int screen_height;
static int verbose;

/* libXtst is loaded dynamically because the runtime image has the library but
 * not the -dev header. Keeping the build dependency to libX11 only makes the
 * bridge installable on the managed host without adding packages. */
typedef int (*xtst_query_fn)(Display *, int *, int *, int *, int *);
typedef int (*xtst_fake_key_fn)(Display *, unsigned int, Bool, unsigned long);
typedef int (*xtst_fake_button_fn)(Display *, unsigned int, Bool, unsigned long);
typedef int (*xtst_fake_motion_fn)(Display *, int, int, int, unsigned long);
typedef int (*xtst_fake_relative_fn)(Display *, int, int, unsigned long);

static xtst_query_fn xtst_query;
static xtst_fake_key_fn xtst_fake_key;
static xtst_fake_button_fn xtst_fake_button;
static xtst_fake_motion_fn xtst_fake_motion;
static xtst_fake_relative_fn xtst_fake_relative;

static void logmsg(const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    vfprintf(stderr, fmt, ap);
    va_end(ap);
    fputc('\n', stderr);
    fflush(stderr);
}

static void on_signal(int sig)
{
    (void)sig;
    stop = 1;
}

static bool exact_sunshine_name(const char *name)
{
    return strcmp(name, "Keyboard passthrough") == 0 ||
           strcmp(name, "Mouse passthrough") == 0 ||
           strcmp(name, "Mouse passthrough (absolute)") == 0;
}

static int load_xtst(void)
{
    void *h = dlopen("libXtst.so.6", RTLD_NOW | RTLD_LOCAL);
    if (!h)
        h = dlopen("libXtst.so", RTLD_NOW | RTLD_LOCAL);
    if (!h) {
        logmsg("cannot load libXtst: %s", dlerror());
        return -1;
    }
    xtst_query = (xtst_query_fn)dlsym(h, "XTestQueryExtension");
    xtst_fake_key = (xtst_fake_key_fn)dlsym(h, "XTestFakeKeyEvent");
    xtst_fake_button = (xtst_fake_button_fn)dlsym(h, "XTestFakeButtonEvent");
    xtst_fake_motion = (xtst_fake_motion_fn)dlsym(h, "XTestFakeMotionEvent");
    xtst_fake_relative = (xtst_fake_relative_fn)dlsym(h, "XTestFakeRelativeMotionEvent");
    if (!xtst_query || !xtst_fake_key || !xtst_fake_button || !xtst_fake_motion) {
        logmsg("libXtst is missing a required XTEST entry point");
        return -1;
    }
    return 0;
}

static KeySym linux_keysym(unsigned code)
{
    switch (code) {
    case KEY_ESC: return XK_Escape;
    case KEY_1: return XK_1; case KEY_2: return XK_2; case KEY_3: return XK_3;
    case KEY_4: return XK_4; case KEY_5: return XK_5; case KEY_6: return XK_6;
    case KEY_7: return XK_7; case KEY_8: return XK_8; case KEY_9: return XK_9;
    case KEY_0: return XK_0;
    case KEY_MINUS: return XK_minus; case KEY_EQUAL: return XK_equal;
    case KEY_BACKSPACE: return XK_BackSpace; case KEY_TAB: return XK_Tab;
    case KEY_Q: return XK_q; case KEY_W: return XK_w; case KEY_E: return XK_e;
    case KEY_R: return XK_r; case KEY_T: return XK_t; case KEY_Y: return XK_y;
    case KEY_U: return XK_u; case KEY_I: return XK_i; case KEY_O: return XK_o;
    case KEY_P: return XK_p;
    case KEY_LEFTBRACE: return XK_bracketleft; case KEY_RIGHTBRACE: return XK_bracketright;
    case KEY_ENTER: return XK_Return; case KEY_LEFTCTRL: return XK_Control_L;
    case KEY_A: return XK_a; case KEY_S: return XK_s; case KEY_D: return XK_d;
    case KEY_F: return XK_f; case KEY_G: return XK_g; case KEY_H: return XK_h;
    case KEY_J: return XK_j; case KEY_K: return XK_k; case KEY_L: return XK_l;
    case KEY_SEMICOLON: return XK_semicolon; case KEY_APOSTROPHE: return XK_apostrophe;
    case KEY_GRAVE: return XK_grave; case KEY_LEFTSHIFT: return XK_Shift_L;
    case KEY_BACKSLASH: return XK_backslash;
    case KEY_Z: return XK_z; case KEY_X: return XK_x; case KEY_C: return XK_c;
    case KEY_V: return XK_v; case KEY_B: return XK_b; case KEY_N: return XK_n;
    case KEY_M: return XK_m;
    case KEY_COMMA: return XK_comma; case KEY_DOT: return XK_period;
    case KEY_SLASH: return XK_slash; case KEY_RIGHTSHIFT: return XK_Shift_R;
    case KEY_KPASTERISK: return XK_KP_Multiply; case KEY_LEFTALT: return XK_Alt_L;
    case KEY_SPACE: return XK_space; case KEY_CAPSLOCK: return XK_Caps_Lock;
    case KEY_F1: return XK_F1; case KEY_F2: return XK_F2; case KEY_F3: return XK_F3;
    case KEY_F4: return XK_F4; case KEY_F5: return XK_F5; case KEY_F6: return XK_F6;
    case KEY_F7: return XK_F7; case KEY_F8: return XK_F8; case KEY_F9: return XK_F9;
    case KEY_F10: return XK_F10; case KEY_NUMLOCK: return XK_Num_Lock;
    case KEY_SCROLLLOCK: return XK_Scroll_Lock;
    case KEY_KP7: return XK_KP_7; case KEY_KP8: return XK_KP_8; case KEY_KP9: return XK_KP_9;
    case KEY_KPMINUS: return XK_KP_Subtract;
    case KEY_KP4: return XK_KP_4; case KEY_KP5: return XK_KP_5; case KEY_KP6: return XK_KP_6;
    case KEY_KPPLUS: return XK_KP_Add;
    case KEY_KP1: return XK_KP_1; case KEY_KP2: return XK_KP_2; case KEY_KP3: return XK_KP_3;
    case KEY_KP0: return XK_KP_0; case KEY_KPDOT: return XK_KP_Decimal;
    case KEY_102ND: return XK_less; case KEY_F11: return XK_F11; case KEY_F12: return XK_F12;
    case KEY_KPENTER: return XK_KP_Enter; case KEY_RIGHTCTRL: return XK_Control_R;
    case KEY_KPSLASH: return XK_KP_Divide; case KEY_SYSRQ: return XK_Print;
    case KEY_RIGHTALT: return XK_Alt_R; case KEY_HOME: return XK_Home;
    case KEY_UP: return XK_Up; case KEY_PAGEUP: return XK_Prior;
    case KEY_LEFT: return XK_Left; case KEY_RIGHT: return XK_Right;
    case KEY_END: return XK_End; case KEY_DOWN: return XK_Down;
    case KEY_PAGEDOWN: return XK_Next; case KEY_INSERT: return XK_Insert;
    case KEY_DELETE: return XK_Delete; case KEY_MUTE: return XF86XK_AudioMute;
    case KEY_VOLUMEDOWN: return XF86XK_AudioLowerVolume;
    case KEY_VOLUMEUP: return XF86XK_AudioRaiseVolume;
    case KEY_POWER: return XF86XK_PowerOff; case KEY_KPEQUAL: return XK_KP_Equal;
    case KEY_PAUSE: return XK_Pause; case KEY_LEFTMETA: return XK_Super_L;
    case KEY_RIGHTMETA: return XK_Super_R; case KEY_COMPOSE: return XK_Menu;
    case KEY_STOP: return XK_Cancel; case KEY_MENU: return XK_Menu;
    case KEY_CALC: return XF86XK_Calculator; case KEY_SLEEP: return XF86XK_Sleep;
    case KEY_WAKEUP: return XF86XK_WakeUp; case KEY_MAIL: return XF86XK_Mail;
    case KEY_BACK: return XF86XK_Back; case KEY_FORWARD: return XF86XK_Forward;
    case KEY_NEXTSONG: return XF86XK_AudioNext;
    case KEY_PLAYPAUSE: return XF86XK_AudioPlay;
    case KEY_PREVIOUSSONG: return XF86XK_AudioPrev;
    case KEY_STOPCD: return XF86XK_AudioStop; case KEY_HOMEPAGE: return XF86XK_HomePage;
    case KEY_REFRESH: return XF86XK_Refresh; case KEY_SEARCH: return XF86XK_Search;
    case KEY_BRIGHTNESSDOWN: return XF86XK_MonBrightnessDown;
    case KEY_BRIGHTNESSUP: return XF86XK_MonBrightnessUp;
    case KEY_SWITCHVIDEOMODE: return XF86XK_Display;
    case KEY_F13: return XK_F13; case KEY_F14: return XK_F14; case KEY_F15: return XK_F15;
    case KEY_F16: return XK_F16; case KEY_F17: return XK_F17; case KEY_F18: return XK_F18;
    case KEY_F19: return XK_F19; case KEY_F20: return XK_F20; case KEY_F21: return XK_F21;
    case KEY_F22: return XK_F22; case KEY_F23: return XK_F23; case KEY_F24: return XK_F24;
    default: return NoSymbol;
    }
}

static int mouse_button(unsigned code)
{
    switch (code) {
    case BTN_LEFT: return 1;
    case BTN_MIDDLE: return 2;
    case BTN_RIGHT: return 3;
    case BTN_SIDE: return 8;
    case BTN_EXTRA: return 9;
    case BTN_FORWARD: return 10;
    case BTN_BACK: return 11;
    case BTN_TASK: return 12;
    default: return -1;
    }
}

static void read_abs(struct device *dev, int code, int *min, int *max)
{
    struct input_absinfo info;
    if (ioctl(dev->fd, EVIOCGABS(code), &info) == 0) {
        *min = info.minimum;
        *max = info.maximum;
    } else {
        *min = 0;
        *max = 0;
    }
}

static int open_device(const char *path)
{
    int fd = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0)
        return -1;
    return fd;
}

static void add_device(struct device *devs, int *count, const char *path, const char *name)
{
    if (*count >= MAX_DEVICES)
        return;
    for (int i = 0; i < *count; ++i)
        if (strcmp(devs[i].path, path) == 0)
            return;
    int fd = open_device(path);
    if (fd < 0) {
        if (verbose)
            logmsg("cannot open %s (%s): %s", path, name, strerror(errno));
        return;
    }
    struct device *d = &devs[*count];
    memset(d, 0, sizeof(*d));
    d->fd = fd;
    snprintf(d->path, sizeof(d->path), "%s", path);
    snprintf(d->name, sizeof(d->name), "%s", name);
    d->absolute = strstr(name, "absolute") != NULL;
    read_abs(d, ABS_X, &d->abs_x_min, &d->abs_x_max);
    read_abs(d, ABS_Y, &d->abs_y_min, &d->abs_y_max);
    (*count)++;
    logmsg("attached %s (%s)%s", path, name, d->absolute ? " [absolute]" : "");
}

static void scan_devices(struct device *devs, int *count)
{
    glob_t g;
    memset(&g, 0, sizeof(g));
    if (glob("/sys/class/input/event*", GLOB_NOSORT, NULL, &g) != 0) {
        globfree(&g);
        return;
    }
    for (size_t i = 0; i < g.gl_pathc; ++i) {
        char name_path[PATH_MAX];
        char name[256] = {0};
        snprintf(name_path, sizeof(name_path), "%s/device/name", g.gl_pathv[i]);
        int nfd = open(name_path, O_RDONLY | O_CLOEXEC);
        if (nfd < 0)
            continue;
        ssize_t n = read(nfd, name, sizeof(name) - 1);
        close(nfd);
        if (n <= 0)
            continue;
        name[n] = '\0';
        char *nl = strchr(name, '\n');
        if (nl)
            *nl = '\0';
        if (!exact_sunshine_name(name))
            continue;
        const char *base = strrchr(g.gl_pathv[i], '/');
        char dev_path[PATH_MAX];
        snprintf(dev_path, sizeof(dev_path), "/dev/input/%s", base ? base + 1 : g.gl_pathv[i]);
        add_device(devs, count, dev_path, name);
    }
    globfree(&g);
}

static void remove_device(struct device *devs, int *count, int idx)
{
    logmsg("detached %s (%s)", devs[idx].path, devs[idx].name);
    close(devs[idx].fd);
    memmove(&devs[idx], &devs[idx + 1], sizeof(devs[0]) * (size_t)(*count - idx - 1));
    (*count)--;
}

static void handle_event(struct device *dev, const struct input_event *ev,
                         int *rel_dx, int *rel_dy, int *wheel, int *hwheel,
                         int *abs_x, int *abs_y, bool *have_abs)
{
    if (ev->type == EV_KEY) {
        if (ev->code >= BTN_MISC) {
            int btn = mouse_button(ev->code);
            if (btn > 0)
                xtst_fake_button(dpy, (unsigned)btn, ev->value != 0, CurrentTime);
        } else {
            KeySym sym = linux_keysym(ev->code);
            if (sym != NoSymbol) {
                KeyCode kc = XKeysymToKeycode(dpy, sym);
                if (kc)
                    xtst_fake_key(dpy, kc, ev->value != 0, CurrentTime);
            } else if (verbose) {
                logmsg("unmapped key code %u from %s", ev->code, dev->name);
            }
        }
    } else if (ev->type == EV_REL) {
        if (ev->code == REL_X) *rel_dx += ev->value;
        else if (ev->code == REL_Y) *rel_dy += ev->value;
        else if (ev->code == REL_WHEEL) *wheel += ev->value;
        else if (ev->code == REL_HWHEEL) *hwheel += ev->value;
    } else if (ev->type == EV_ABS) {
        if (ev->code == ABS_X) { *abs_x = ev->value; *have_abs = true; }
        else if (ev->code == ABS_Y) { *abs_y = ev->value; *have_abs = true; }
    } else if (ev->type == EV_SYN && ev->code == SYN_REPORT) {
        if (*have_abs && dev->absolute) {
            int w = dev->abs_x_max - dev->abs_x_min;
            int h = dev->abs_y_max - dev->abs_y_min;
            if (w > 0 && h > 0) {
                int x = (int)(((long)(*abs_x - dev->abs_x_min) * (screen_width - 1)) / w);
                int y = (int)(((long)(*abs_y - dev->abs_y_min) * (screen_height - 1)) / h);
                if (x < 0)
                    x = 0;
                if (x >= screen_width)
                    x = screen_width - 1;
                if (y < 0)
                    y = 0;
                if (y >= screen_height)
                    y = screen_height - 1;
                xtst_fake_motion(dpy, -1, x, y, CurrentTime);
            }
            *have_abs = false;
        }
        if ((*rel_dx || *rel_dy) && xtst_fake_relative) {
            xtst_fake_relative(dpy, *rel_dx, *rel_dy, CurrentTime);
        }
        *rel_dx = 0;
        *rel_dy = 0;
        while (*wheel != 0) {
            int btn = *wheel > 0 ? 4 : 5;
            xtst_fake_button(dpy, (unsigned)btn, True, CurrentTime);
            xtst_fake_button(dpy, (unsigned)btn, False, CurrentTime);
            *wheel += *wheel > 0 ? -1 : 1;
        }
        while (*hwheel != 0) {
            int btn = *hwheel > 0 ? 7 : 6;
            xtst_fake_button(dpy, (unsigned)btn, True, CurrentTime);
            xtst_fake_button(dpy, (unsigned)btn, False, CurrentTime);
            *hwheel += *hwheel > 0 ? -1 : 1;
        }
        XFlush(dpy);
    }
}

static int list_devices(void)
{
    glob_t g;
    int found = 0;
    memset(&g, 0, sizeof(g));
    if (glob("/sys/class/input/event*", GLOB_NOSORT, NULL, &g) != 0) {
        globfree(&g);
        return 2;
    }
    for (size_t i = 0; i < g.gl_pathc; ++i) {
        char name_path[PATH_MAX];
        char name[256] = {0};
        snprintf(name_path, sizeof(name_path), "%s/device/name", g.gl_pathv[i]);
        int nfd = open(name_path, O_RDONLY | O_CLOEXEC);
        if (nfd < 0)
            continue;
        ssize_t n = read(nfd, name, sizeof(name) - 1);
        close(nfd);
        if (n <= 0)
            continue;
        name[n] = '\0';
        char *nl = strchr(name, '\n');
        if (nl)
            *nl = '\0';
        if (!exact_sunshine_name(name))
            continue;
        const char *base = strrchr(g.gl_pathv[i], '/');
        char dev_path[PATH_MAX];
        snprintf(dev_path, sizeof(dev_path), "/dev/input/%s", base ? base + 1 : g.gl_pathv[i]);
        printf("%s\t%s\t%s\n", dev_path, name, access(dev_path, R_OK) == 0 ? "readable" : "not-readable");
        found++;
    }
    globfree(&g);
    return found ? 0 : 1;
}

int main(int argc, char **argv)
{
    const char *display = getenv("DISPLAY");
    bool list = false;
    for (int i = 1; i < argc; ++i) {
        if (strcmp(argv[i], "--display") == 0 && i + 1 < argc)
            display = argv[++i];
        else if (strcmp(argv[i], "--list") == 0)
            list = true;
        else if (strcmp(argv[i], "-v") == 0 || strcmp(argv[i], "--verbose") == 0)
            verbose = 1;
        else if (strcmp(argv[i], "-h") == 0 || strcmp(argv[i], "--help") == 0) {
            printf("usage: %s [--display :94] [--list] [-v]\n", argv[0]);
            return 0;
        }
    }
    if (list)
        return list_devices();
    if (!display)
        display = ":94";

    dpy = XOpenDisplay(display);
    if (!dpy) {
        logmsg("cannot open X display %s", display);
        return 1;
    }
    if (load_xtst() != 0)
        return 1;
    int ev, err, maj, min;
    if (!xtst_query(dpy, &ev, &err, &maj, &min)) {
        logmsg("X display %s has no XTEST extension", display);
        return 1;
    }
    screen_width = DisplayWidth(dpy, DefaultScreen(dpy));
    screen_height = DisplayHeight(dpy, DefaultScreen(dpy));
    logmsg("bridge ready: display=%s screen=%dx%d", display, screen_width, screen_height);

    signal(SIGTERM, on_signal);
    signal(SIGINT, on_signal);

    struct device devs[MAX_DEVICES];
    int count = 0;
    scan_devices(devs, &count);
    if (count == 0)
        logmsg("no Sunshine passthrough devices yet; waiting for a client");

    int rel_dx = 0, rel_dy = 0, wheel = 0, hwheel = 0;
    int abs_x = 0, abs_y = 0;
    bool have_abs = false;

    while (!stop) {
        struct pollfd pfds[MAX_DEVICES];
        for (int i = 0; i < count; ++i) {
            pfds[i].fd = devs[i].fd;
            pfds[i].events = POLLIN;
            pfds[i].revents = 0;
        }
        int rc = poll(pfds, (nfds_t)count, RESCAN_MS);
        if (rc > 0) {
            for (int i = 0; i < count; ++i) {
                if (!(pfds[i].revents & (POLLIN | POLLHUP | POLLERR)))
                    continue;
                struct input_event ev;
                ssize_t n;
                while ((n = read(devs[i].fd, &ev, sizeof(ev))) == (ssize_t)sizeof(ev)) {
                    handle_event(&devs[i], &ev, &rel_dx, &rel_dy, &wheel, &hwheel,
                                 &abs_x, &abs_y, &have_abs);
                }
                if (n < 0 && errno != EAGAIN && errno != EWOULDBLOCK) {
                    remove_device(devs, &count, i);
                    i--;
                }
            }
        }
        /* A uinput device appears only when Sunshine creates it. Rescan keeps
         * the bridge attached across client reconnects without restarting. */
        scan_devices(devs, &count);
    }
    for (int i = 0; i < count; ++i)
        close(devs[i].fd);
    XCloseDisplay(dpy);
    return 0;
}
