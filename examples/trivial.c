#define UARTX  ((volatile int*)0x10100000)
void _start() {
  *UARTX = 'H';
  *UARTX = 'e';
  *UARTX = 'l';
  *UARTX = 'l';
  *UARTX = 'o';
  *UARTX = '\n';
  for (;;)
    ;
}
