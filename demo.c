#include "prelude.h"

int main(int c, char **v) {
    vid_setmode(400,200);
    puts("Welcome to ");
    cursor_fg = 63 | (31 << 12);
    cursor_bg = 0;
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

    for (;;) {
      int c = getchar();
      if (c == '!') {
	for (int i = 1; i < 100000; i += i+1) {
	    putint(i, &console_putchar);
	    putchar('\n');
	}
      } else if (c == '?') {
	for (int j = 0; j < 4; ++j)
	  for (int i = 0; i < 100000; ++i)
	    FB[i] ^= i;

	for (int y = 100; y < 200; y++)
	  for (int x = 100; x < y; ++x) {
	    volatile unsigned char *p = FB + y * 400 + x;
	    *p ^= 255;
	  }
      } else if (' ' <= c && c <= 127 || c == '\n')
	putchar(c);
      else {
	putchar('\\');
	putchar('x');
	for (int i = 0; i < 4; ++i)
	  putchar("012345678abcdef"[(c >> (12 - i*4)) & 15]);
      }
    }
}
