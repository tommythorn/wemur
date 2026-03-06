#include "prelude.h"

/* ── WFI helper ─────────────────────────────────────────────────────────────
   Emits the RISC-V "wait for interrupt" instruction.  The emulator wakes the
   CPU either when a UART byte arrives or at the next vsync frame boundary,
   so this burns zero host cycles while the VM is idle. */
static inline void wfi(void) {
    __asm__ volatile ("wfi");
}

/* ── Patched getchar with WFI ───────────────────────────────────────────────
   Replaces the busy-spin in prelude.h's console_getchar with a wfi before
   each poll so idle wait costs nothing on the host.  Cursor blink logic is
   preserved exactly. */
#undef getchar
static int getchar(void) {
    int inverted_cursor = 0;
    int key;
    const int FPS   = 60;
    const int DELTA = FPS / 2 / 2; /* cursor blink: 2 Hz, two half-periods */
    int f_flip = VIDREG[vid_frameno];

    while ((key = *UARTR) & 0x80000000) {
        wfi(); /* sleep until vsync or UART byte */
        int f = VIDREG[vid_frameno];
        if (f >= f_flip) {
            f_flip = f + DELTA;
            vid_invert_char(cursor_x, cursor_y);
            inverted_cursor ^= 1;
        }
    }

    if (inverted_cursor)
        vid_invert_char(cursor_x, cursor_y);

    return key;
}

/* ── Escape sequence parser ─────────────────────────────────────────────────
   Reads a complete VT/xterm escape sequence from UART and returns a synthetic
   key code > 127 that the line editor understands.

   Sequences we generate (from lib.rs swipe/tap):
     \x1b[A   cursor up        → KEY_UP
     \x1b[B   cursor down      → KEY_DOWN
     \x1b[C   cursor right     → KEY_RIGHT
     \x1b[D   cursor left      → KEY_LEFT
     \x1b[H   Home             → KEY_HOME
     \x1b[F   End              → KEY_END
     \x1b[5~  PgUp             → KEY_PGUP
     \x1b[6~  PgDn             → KEY_PGDN
   Ctrl-A (\x01) and Ctrl-E (\x05) are single-byte and handled directly.   */

#define KEY_UP    0x101
#define KEY_DOWN  0x102
#define KEY_RIGHT 0x103
#define KEY_LEFT  0x104
#define KEY_HOME  0x105
#define KEY_END   0x106
#define KEY_PGUP  0x107
#define KEY_PGDN  0x108
#define KEY_DEL   0x109  /* \x1b[3~ */

/* Read one raw byte without cursor-blink overhead (used inside escape parser
   where we expect bytes to arrive in rapid succession). */
static int raw_byte(void) {
    int k;
    while ((k = *UARTR) & 0x80000000)
        wfi();
    return k & 0xFF;
}

static int read_key(void) {
    int c = getchar();
    if (c != 0x1b)
        return c;

    /* Got ESC — peek at next byte */
    int c2 = raw_byte();
    if (c2 != '[' && c2 != 'O')
        return c2; /* bare ESC or ESC O — ignore prefix, return payload */

    int c3 = raw_byte();
    switch (c3) {
        case 'A': return KEY_UP;
        case 'B': return KEY_DOWN;
        case 'C': return KEY_RIGHT;
        case 'D': return KEY_LEFT;
        case 'H': return KEY_HOME;
        case 'F': return KEY_END;
        default:  break; /* numeric sequence: \x1b[ <digits> ~ */
    }

    /* Collect digits then the terminating ~ */
    int num = 0;
    int ch = c3;
    while (ch >= '0' && ch <= '9') {
        num = num * 10 + (ch - '0');
        ch = raw_byte();
    }
    /* ch should now be '~' */
    switch (num) {
        case 1: return KEY_HOME;   /* \x1b[1~ */
        case 4: return KEY_END;    /* \x1b[4~ */
        case 5: return KEY_PGUP;
        case 6: return KEY_PGDN;
        case 3: return KEY_DEL;
        default: return 0; /* unknown — discard */
    }
}

/* ── Simple line editor ─────────────────────────────────────────────────────
   Reads one line with full cursor movement and editing.
   Arrow keys move the cursor; Home/End jump; Ctrl-A/Ctrl-E do the same.
   Backspace deletes left; DEL deletes right.  Returns length (without NUL). */

#define LINE_MAX 256

static void redraw_from(char *buf, int len, int pos, int disp_col_start) {
    /* Redraws buf[pos..len] at the current cursor position, then
       overwrites one extra space to erase any leftover character,
       then moves the display cursor back to 'pos'. */
    int saved_x = cursor_x;
    int saved_y = cursor_y;

    /* Print from pos to end of buffer */
    for (int i = pos; i < len; i++)
        console_putchar(buf[i]);
    console_putchar(' '); /* erase ghost char at old end */

    /* Restore display cursor to logical position 'pos' */
    cursor_x = saved_x;
    cursor_y = saved_y;
}

static int readline(char *buf) {
    int len = 0;  /* number of chars in buffer */
    int pos = 0;  /* insertion point */
    int start_x = cursor_x;
    int start_y = cursor_y;

    for (;;) {
        int k = read_key();

        if (k == '\n' || k == '\r') {
            /* Move display cursor to end of line before returning */
            cursor_x = start_x;
            cursor_y = start_y;
            for (int i = 0; i < len; i++)
                console_putchar(buf[i]);
            console_putchar('\n');
            buf[len] = '\0';
            return len;
        }

        if (k == 127 || k == '\b') {
            /* Backspace: delete char to the left of pos */
            if (pos == 0) continue;
            pos--;
            len--;
            for (int i = pos; i < len; i++)
                buf[i] = buf[i+1];
            /* Redraw: step display cursor back one col then redraw tail */
            if (cursor_x > start_x || cursor_y > start_y) {
                if (cursor_x == 0) {
                    cursor_x = COLS - 1;
                    cursor_y--;
                } else {
                    cursor_x--;
                }
            }
            redraw_from(buf, len, pos, start_x);
            continue;
        }

        if (k == KEY_DEL) {
            /* Delete char under cursor */
            if (pos == len) continue;
            len--;
            for (int i = pos; i < len; i++)
                buf[i] = buf[i+1];
            redraw_from(buf, len, pos, start_x);
            continue;
        }

        if (k == KEY_LEFT || k == '\x02' /* Ctrl-B */) {
            if (pos == 0) continue;
            pos--;
            if (cursor_x == 0) {
                cursor_x = COLS - 1;
                cursor_y--;
            } else {
                cursor_x--;
            }
            continue;
        }

        if (k == KEY_RIGHT || k == '\x06' /* Ctrl-F */) {
            if (pos == len) continue;
            console_putchar(buf[pos]); /* advances cursor_x/y */
            pos++;
            continue;
        }

        if (k == KEY_HOME || k == '\x01' /* Ctrl-A */) {
            cursor_x = start_x;
            cursor_y = start_y;
            pos = 0;
            continue;
        }

        if (k == KEY_END || k == '\x05' /* Ctrl-E */) {
            /* Advance display cursor to end */
            cursor_x = start_x;
            cursor_y = start_y;
            for (int i = 0; i < len; i++)
                console_putchar(buf[i]);
            pos = len;
            continue;
        }

        if (k == KEY_UP || k == KEY_DOWN || k == KEY_PGUP || k == KEY_PGDN) {
            /* No history yet — just move the visible cursor up/down one row
               so swipe-up/down still feels responsive. */
            if ((k == KEY_UP || k == KEY_PGUP) && cursor_y > 0)
                cursor_y--;
            else if ((k == KEY_DOWN || k == KEY_PGDN) && cursor_y < ROWS - 1)
                cursor_y++;
            continue;
        }

        /* Printable ASCII: insert at pos */
        if (k >= ' ' && k < 127) {
            if (len >= LINE_MAX - 1) continue;
            /* Shift tail right */
            for (int i = len; i > pos; i--)
                buf[i] = buf[i-1];
            buf[pos] = (char)k;
            len++;
            pos++;
            /* Redraw from the newly inserted char */
            int rx = cursor_x, ry = cursor_y;
            for (int i = pos - 1; i < len; i++)
                console_putchar(buf[i]);
            /* Restore display cursor to new pos (one right of insert point) */
            cursor_x = rx;
            cursor_y = ry;
            /* Now advance past the inserted char */
            if (cursor_x == COLS - 1) {
                cursor_x = 0;
                cursor_y++;
            } else {
                cursor_x++;
            }
            continue;
        }
    }
}

/* ── Demo: run some graphics and number printing ───────────────────────────*/

static void run_numbers(void) {
    puts("Powers × 2 up to 100000:\n");
    for (int i = 1; i < 100000; i += i + 1) {
        putint(i, &console_putchar);
        putchar('\n');
    }
}

static void run_graphics(void) {
    puts("XOR pattern...\n");
    for (int j = 0; j < 4; ++j)
        for (int i = 0; i < 100000; ++i)
            FB[i] ^= i;

    for (int y = 100; y < 200; y++)
        for (int x = 100; x < y; ++x) {
            volatile u16 *p = FB + y * 400 + x;
            *p ^= ~0;
        }
    puts("done.\n");
}

/* ── Main ───────────────────────────────────────────────────────────────────*/

int main(int c, char **v) {
    // We need to use the same color and only change intensity to
    // avoid weird artifacts
    cursor_fg = ~0;
    cursor_bg = (1 << 11) | (1 << 5) | 1;
    puts("Welcome to RV32IMC on WASM\n"
         "\n"
         "Line editor commands:\n"
         "  Arrow keys / swipe  move cursor\n"
         "  Home / Ctrl-A       start of line\n"
         "  End  / Ctrl-E       end of line\n"
         "  Backspace / DEL     delete\n"
         "\n"
         "Commands: !  print numbers    ?  graphics\n"
         "\n");

    char buf[LINE_MAX];

    for (;;) {
        puts("> ");

        int n = readline(buf);
        if (n == 0)
            continue;

        if (buf[0] == '!') {
            run_numbers();
        } else if (buf[0] == '?') {
            run_graphics();
        } else {
            /* Echo back with decoration */
            puts("You typed: ");
            puts(buf);
            putchar('\n');
        }
    }
}
