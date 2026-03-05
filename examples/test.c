#define FB   ((volatile unsigned char*)0x10000000)
#define UARTX ((volatile int*)0x10100000)
#define UARTR ((volatile int*)0x10100004)

void _start() {
  *((volatile unsigned char*)0x10000000) = 0x42;
  for (int c = 0; c < 256; ++c) {
    char *s = "New Hellorld!\n";
    while (*s) {
      *UARTX = *s++;
    }

    for (int y = 100; y < 200; y++)
      for (int x = 100; x < 200; ++x) {
	volatile char *p = FB + y * 640 + x;
	*p = c;
      }
  }	

  int pos = 0;
  while (1) {
    int c = *UARTR;
    if (c & 0x80000000) continue; // empty
    c &= 0xFF;
    if (c) FB[pos++ % (640*480)] = c;
    if (c == '\n') *UARTX = '\n';
  }
}
