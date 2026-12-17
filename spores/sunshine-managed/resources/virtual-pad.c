/*
 * Canvas virtual gamepad injector for input diagnostics.
 *
 * Creates one temporary uinput gamepad, emits a short deterministic sequence,
 * then destroys it. It does not touch Sunshine, existing devices, or mappings.
 *
 * Build:
 *   cc -O2 -o canvas-virtual-pad virtual-pad.c
 */
#include <fcntl.h>
#include <linux/input.h>
#include <linux/uinput.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include <stdlib.h>
#include <errno.h>

static int emit(int fd, int type, int code, int value)
{
    struct input_event ev;
    memset(&ev, 0, sizeof(ev));
    ev.type = type;
    ev.code = code;
    ev.value = value;
    if (write(fd, &ev, sizeof(ev)) != sizeof(ev)) {
        perror("write input_event");
        return -1;
    }
    return 0;
}

static int syn(int fd)
{
    return emit(fd, EV_SYN, SYN_REPORT, 0);
}

int main(int argc, char **argv)
{
    int fd = open("/dev/uinput", O_WRONLY | O_NONBLOCK);
    if (fd < 0) {
        perror("open /dev/uinput");
        return 1;
    }

    ioctl(fd, UI_SET_EVBIT, EV_KEY);
    ioctl(fd, UI_SET_EVBIT, EV_ABS);
    ioctl(fd, UI_SET_EVBIT, EV_SYN);

    const int keys[] = {
        BTN_SOUTH, BTN_EAST, BTN_NORTH, BTN_WEST,
        BTN_TL, BTN_TR, BTN_SELECT, BTN_START, BTN_MODE,
        BTN_THUMBL, BTN_THUMBR,
    };
    for (unsigned i = 0; i < sizeof(keys) / sizeof(keys[0]); ++i)
        ioctl(fd, UI_SET_KEYBIT, keys[i]);

    const int axes[] = {
        ABS_X, ABS_Y, ABS_RX, ABS_RY, ABS_Z, ABS_RZ,
        ABS_HAT0X, ABS_HAT0Y,
    };
    for (unsigned i = 0; i < sizeof(axes) / sizeof(axes[0]); ++i)
        ioctl(fd, UI_SET_ABSBIT, axes[i]);

    struct uinput_abs_setup abs_setup;
    memset(&abs_setup, 0, sizeof(abs_setup));
    for (unsigned i = 0; i < sizeof(axes) / sizeof(axes[0]); ++i) {
        abs_setup.code = axes[i];
        if (axes[i] == ABS_HAT0X || axes[i] == ABS_HAT0Y) {
            abs_setup.absinfo.minimum = -1;
            abs_setup.absinfo.maximum = 1;
        } else {
            abs_setup.absinfo.minimum = -32768;
            abs_setup.absinfo.maximum = 32767;
        }
        abs_setup.absinfo.fuzz = 0;
        abs_setup.absinfo.flat = 0;
        ioctl(fd, UI_ABS_SETUP, &abs_setup);
    }

    struct uinput_setup setup;
    memset(&setup, 0, sizeof(setup));
    snprintf(setup.name, UINPUT_MAX_NAME_SIZE, "Canvas Test Gamepad");
    setup.id.bustype = BUS_USB;
    setup.id.vendor = 0x045e;
    setup.id.product = 0x028e;
    setup.id.version = 0x0110;
    ioctl(fd, UI_DEV_SETUP, &setup);
    if (ioctl(fd, UI_DEV_CREATE) < 0) {
        perror("UI_DEV_CREATE");
        close(fd);
        return 1;
    }
    int delay = argc > 1 ? atoi(argv[1]) : 1;
    if (delay < 0) delay = 0;
    fprintf(stdout, "created Canvas Test Gamepad delay=%ds\n", delay);
    fflush(stdout);
    sleep(1);
    if (delay > 0) sleep(delay);

    /* Move the left stick and press buttons in a visible sequence. */
    emit(fd, EV_ABS, ABS_X, 20000); syn(fd); sleep(1);
    emit(fd, EV_ABS, ABS_Y, -18000); syn(fd); sleep(1);
    emit(fd, EV_KEY, BTN_SOUTH, 1); syn(fd); sleep(1);
    emit(fd, EV_KEY, BTN_SOUTH, 0); syn(fd); sleep(1);
    emit(fd, EV_KEY, BTN_EAST, 1); syn(fd); sleep(1);
    emit(fd, EV_KEY, BTN_EAST, 0); syn(fd); sleep(1);
    emit(fd, EV_KEY, BTN_START, 1); syn(fd); sleep(1);
    emit(fd, EV_KEY, BTN_START, 0); syn(fd); sleep(1);
    emit(fd, EV_ABS, ABS_X, 0); emit(fd, EV_ABS, ABS_Y, 0); syn(fd);

    fprintf(stdout, "event sequence complete\n");
    fflush(stdout);
    ioctl(fd, UI_DEV_DESTROY);
    close(fd);
    return 0;
}
