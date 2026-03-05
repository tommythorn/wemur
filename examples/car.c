#include "prelude.h"

static u32 car_yuv420_566_with_header[32 + 640*427] = {
#include "car.h"
};

int main(int c, char **v) {
    vid_setmode(car_yuv420_566_with_header[24/4], car_yuv420_566_with_header[28/4]);

    u8 *dst = (u8 *) FB;
    u8 *src = (u8 *)car_yuv420_566_with_header + 32;
    u32 size = FB_SIZE;
    u8 *end = src + size;
    int w = VIDREG[vid_width];

    // Reformat the YUV image
    int row = 0;
    int col = 0;
    while (size > 0) {
	dst[0] = src[0];
	dst[1] = src[1];
	dst[w] = src[2];
	dst[w+1] = src[3];
	col += 2;
	src += 4;
	dst += 2;
	if (col == w)
	    dst += w, col = 0;
	size -= 4;
    }

    cursor_fg = 0;
    cursor_bg = 31 * 4096 + 63;
    puts("Welcome to ");
    puts("RV32IMC on WASM");

    puts(" demo\n"
	 "\n"
	 "This is a from-scratch design that is design study for Simmerv\n"
	 "Remarkable features:\n"
	 " - A *pure* Rust WASM application (apart from 4 lines of Javascript)\n"
	 " - Fully persistent VM state (via OPFS)\n"
	 " - Full state can be saved and loaded\n"
	 " - With graphics frame buffer (demo uses the spleentt font)\n"
	 " - Demo uses smooth scrolling list it should\n"
	 "Demo is in demo.c in this repo\n"
	 "\n\nPlease type something ('!' prints a list of numbers, '?' runs some graphics): ");


    for (;;);
}
