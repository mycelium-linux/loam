/*
 * Canvas Arcade input test: a tiny SDL2 joystick/keyboard scope.
 *
 * Build:
 *   cc -O2 -o canvas-input-test input-test.c $(sdl2-config --cflags --libs)
 *
 * The window title reports connected joysticks and the last event. The scope
 * shows the first pad's left stick, triggers, 16 buttons, hat, and keyboard
 * activity. It only reads input; it does not create or remap devices.
 */
#include <SDL2/SDL.h>
#include <stdio.h>
#include <string.h>

#define MAX_PADS 8
#define MAX_BUTTONS 16

static SDL_Joystick *pads[MAX_PADS];
static SDL_JoystickID pad_ids[MAX_PADS];
static int pad_count;
static char last_event[160] = "waiting for input";
static int keyboard_seen;

static void draw_rect(SDL_Renderer *r, int x, int y, int w, int h, Uint8 cr, Uint8 cg, Uint8 cb)
{
    SDL_Rect q = {x, y, w, h};
    SDL_SetRenderDrawColor(r, cr, cg, cb, 255);
    SDL_RenderFillRect(r, &q);
}

static void draw_scope(SDL_Renderer *r, int cx, int cy, int radius)
{
    SDL_SetRenderDrawColor(r, 95, 100, 110, 255);
    for (int i = -radius; i <= radius; i += 20) {
        SDL_RenderDrawLine(r, cx - radius, cy + i, cx + radius, cy + i);
        SDL_RenderDrawLine(r, cx + i, cy - radius, cx + i, cy + radius);
    }
    SDL_SetRenderDrawColor(r, 210, 215, 225, 255);
    SDL_RenderDrawLine(r, cx - radius, cy, cx + radius, cy);
    SDL_RenderDrawLine(r, cx, cy - radius, cx, cy + radius);
}

int main(void)
{
    if (SDL_Init(SDL_INIT_VIDEO | SDL_INIT_JOYSTICK | SDL_INIT_GAMECONTROLLER | SDL_INIT_EVENTS) != 0) {
        fprintf(stderr, "SDL_Init: %s\n", SDL_GetError());
        return 1;
    }

    SDL_Window *win = SDL_CreateWindow("Canvas Input Test",
                                       SDL_WINDOWPOS_CENTERED, SDL_WINDOWPOS_CENTERED,
                                       960, 540, SDL_WINDOW_RESIZABLE);
    SDL_Renderer *ren = SDL_CreateRenderer(win, -1, SDL_RENDERER_ACCELERATED | SDL_RENDERER_PRESENTVSYNC);
    if (!win || !ren) {
        fprintf(stderr, "SDL window/renderer: %s\n", SDL_GetError());
        return 1;
    }

    for (int i = 0; i < SDL_NumJoysticks() && pad_count < MAX_PADS; ++i) {
        SDL_Joystick *j = SDL_JoystickOpen(i);
        if (j) {
            pads[pad_count] = j;
            pad_ids[pad_count] = SDL_JoystickInstanceID(j);
            fprintf(stdout, "joystick[%d] %s axes=%d buttons=%d hats=%d\n",
                    pad_count, SDL_JoystickName(j), SDL_JoystickNumAxes(j),
                    SDL_JoystickNumButtons(j), SDL_JoystickNumHats(j));
            pad_count++;
        }
    }
    fflush(stdout);

    int running = 1;
    Uint32 title_at = 0;
    while (running) {
        SDL_Event e;
        while (SDL_PollEvent(&e)) {
            if (e.type == SDL_QUIT) {
                running = 0;
            } else if (e.type == SDL_JOYDEVICEADDED && pad_count < MAX_PADS) {
                SDL_Joystick *j = SDL_JoystickOpen(e.jdevice.which);
                if (j) {
                    pads[pad_count] = j;
                    pad_ids[pad_count] = SDL_JoystickInstanceID(j);
                    snprintf(last_event, sizeof(last_event), "added: %s", SDL_JoystickName(j));
                    fprintf(stdout, "joystick added: %s\n", SDL_JoystickName(j));
                    pad_count++;
                }
            } else if (e.type == SDL_JOYDEVICEREMOVED) {
                for (int i = 0; i < pad_count; ++i) {
                    if (pad_ids[i] == e.jdevice.which) {
                        snprintf(last_event, sizeof(last_event), "removed joystick %d", i);
                        SDL_JoystickClose(pads[i]);
                        for (int k = i + 1; k < pad_count; ++k) {
                            pads[k - 1] = pads[k];
                            pad_ids[k - 1] = pad_ids[k];
                        }
                        pad_count--;
                        break;
                    }
                }
            } else if (e.type == SDL_JOYAXISMOTION) {
                snprintf(last_event, sizeof(last_event), "pad %d axis %d = %d",
                         e.jaxis.which, e.jaxis.axis, e.jaxis.value);
            } else if (e.type == SDL_JOYBUTTONDOWN || e.type == SDL_JOYBUTTONUP) {
                snprintf(last_event, sizeof(last_event), "pad %d button %d %s",
                         e.jbutton.which, e.jbutton.button, e.jbutton.state == SDL_PRESSED ? "down" : "up");
            } else if (e.type == SDL_JOYHATMOTION) {
                snprintf(last_event, sizeof(last_event), "pad %d hat %d = %d",
                         e.jhat.which, e.jhat.hat, e.jhat.value);
            } else if (e.type == SDL_KEYDOWN || e.type == SDL_KEYUP) {
                keyboard_seen = 1;
                snprintf(last_event, sizeof(last_event), "key %s %s",
                         SDL_GetKeyName(e.key.keysym.sym), e.type == SDL_KEYDOWN ? "down" : "up");
            }
        }

        int w = 960, h = 540;
        SDL_GetWindowSize(win, &w, &h);
        SDL_SetRenderDrawColor(ren, 22, 24, 28, 255);
        SDL_RenderClear(ren);

        int cx = w / 2, cy = h / 2;
        draw_scope(ren, cx, cy, 180);

        if (pad_count > 0 && SDL_JoystickGetAttached(pads[0])) {
            SDL_Joystick *j = pads[0];
            int ax = SDL_JoystickGetAxis(j, 0);
            int ay = SDL_JoystickGetAxis(j, 1);
            int px = cx + ax * 140 / 32767;
            int py = cy + ay * 140 / 32767;
            draw_rect(ren, px - 9, py - 9, 18, 18, 245, 180, 55);
            for (int b = 0; b < SDL_JoystickNumButtons(j) && b < MAX_BUTTONS; ++b) {
                int on = SDL_JoystickGetButton(j, b);
                draw_rect(ren, 24 + (b % 8) * 58, 36 + (b / 8) * 58, 44, 44,
                          on ? 80 : 48, on ? 220 : 55, on ? 110 : 60);
            }
            int lt = SDL_JoystickGetAxis(j, 4);
            int rt = SDL_JoystickGetAxis(j, 5);
            draw_rect(ren, 24, h - 40, 20 + (lt + 32768) * 200 / 65536, 16, 70, 190, 230);
            draw_rect(ren, w - 244, h - 40, 20 + (rt + 32768) * 200 / 65536, 16, 230, 190, 70);
            int hat = SDL_JoystickGetHat(j, 0);
            int hx = w - 130, hy = 80;
            draw_rect(ren, hx - 3, hy - 3, 66, 66, 48, 55, 60);
            draw_rect(ren, hx + ((hat & SDL_HAT_RIGHT) ? 22 : (hat & SDL_HAT_LEFT) ? -22 : 0),
                          hy + ((hat & SDL_HAT_DOWN) ? 22 : (hat & SDL_HAT_UP) ? -22 : 0), 14, 14, 245, 180, 55);
        } else {
            draw_rect(ren, cx - 120, cy - 14, 240, 28, 170, 55, 55);
        }

        if (keyboard_seen) {
            draw_rect(ren, 24, h - 80, 120, 20, 120, 200, 135);
        }
        SDL_RenderPresent(ren);

        Uint32 now = SDL_GetTicks();
        if (now - title_at > 500) {
            char title[320];
            if (pad_count == 0) {
                snprintf(title, sizeof(title), "Canvas Input Test | no joystick | %s", last_event);
            } else {
                snprintf(title, sizeof(title), "Canvas Input Test | %d pad(s): %s | %s",
                         pad_count, SDL_JoystickName(pads[0]), last_event);
            }
            SDL_SetWindowTitle(win, title);
            title_at = now;
        }
        SDL_Delay(8);
    }

    for (int i = 0; i < pad_count; ++i)
        SDL_JoystickClose(pads[i]);
    SDL_DestroyRenderer(ren);
    SDL_DestroyWindow(win);
    SDL_Quit();
    return 0;
}
