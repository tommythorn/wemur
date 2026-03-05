#define FB     ((volatile unsigned char*)0x20200000)
#define UARTX  ((volatile int*)0x10100000)
void _start() {
  *UARTX = 'H';
  *UARTX = 'e';
  *UARTX = 'l';
  *UARTX = 'l';
  *UARTX = 'o';
  *UARTX = '\n';

  char *p = (char *) FB;
  for (int c = 0; c < 1 << 16; c++) {
      int u = (c >>  0) & 63;
      int v = (c >>  6) & 63;
      int y = (c >> 12) & 15;

      p[0] = (y << 4) | (u & 7);
      p[1] = (y << 4) | (u >> 3);
      p[2] = (y << 4) | (v & 7);
      p[3] = (y << 4) | (v >> 3);
      p += 4;
  }

  //for (;;);


  // test just the UV space, not the seperate Y palette
  for (;;) {
      char *p = (char *) FB;
      char *p_end = p + 640*480;
      int v6u6y4 = 0;
      for (;;) {
	  int y = v6u6y4 & 15;
	  int u = (v6u6y4 >> 4) & 63;
	  int v = (v6u6y4 >> 10) & 63;

	  p[0] = (y << 4) | (u & 7);
	  p[1] = ((y+1) << 4) | (u >> 3);
	  p[2] = ((y+2) << 4) | (v & 7);
	  p[3] = ((y+3) << 4) | (v >> 3);
	  p += 4;
	  if (p == p_end)
	      p = (char *) FB;
	  v6u6y4 += 4;
	  v6u6y4 &= 0xFFFF;
	  if (v6u6y4 == 0)
	      p = (char *) FB;
      }
  }
}
