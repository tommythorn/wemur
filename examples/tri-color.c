#define FB     ((volatile unsigned char*)0x20200000)
#define UARTX  ((volatile int*)0x10100000)
#define UARTR  ((volatile int*)0x10100004)
#define VIDREG ((volatile unsigned int*)0x10000000)
/* VIDREG[0]=width VIDREG[1]=height VIDREG[2]=base VIDREG[3]=offset VIDREG[4]=frame(r/o) */

void _start() {
  /* Point the display at our framebuffer (2 MiB past code base). */
  VIDREG[2] = (unsigned int)FB;
  for (int c = 0; c < 256; ++c) {
    char *s = "Waiting for keypress\n";
    while (*s) {
      *UARTX = *s++;
    }

    int color;
    while ((color = *UARTR) & 0x80000000)
      ;

    for (int y = 100; y < 200; y++)
      for (int x = 100; x < y; ++x) {
        volatile unsigned char *p = FB + y * 640 + x;
        *p = color;
      }
  }

  int pos = 0;
  while (1) {
    int c = *UARTR;
    if (c & 0x80000000) continue; /* empty */
    c &= 0xFF;
    if (c) FB[pos++ % (640*480)] = c;
    if (c == '\n') *UARTX = '\n';
  }
}
