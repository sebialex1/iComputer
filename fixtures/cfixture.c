/* iComputer/Wineglass phase-2 fixture — OUR OWN freestanding C program.
 *
 * No libc headers, no Apple SDK: every symbol below is an import that
 * Wineglass resolves to an explicit stub (printf/malloc/free/memcpy/
 * memset/strlen/puts). Rebuild with fixtures/build_cfixture.sh.
 */

extern int printf(const char *fmt, ...);
extern void *malloc(unsigned long size);
extern void free(void *ptr);
extern void *memcpy(void *dst, const void *src, unsigned long n);
extern void *memset(void *dst, int c, unsigned long n);
extern unsigned long strlen(const char *s);
extern int puts(const char *s);

static const char greeting[] = "hello fixture world";

int main(int argc, char **argv) {
    (void)argc;
    (void)argv;

    /* volatile forces real loads + mul/div instructions at run time
       (otherwise -Os constant-folds everything away). */
    volatile int a = 12;
    volatile int b = 30;
    volatile int d = 2;
    int sum = a + b;
    int product = (a - 5) * 7;
    int quotient = (a + b) / d;

    char buf[32];
    memset(buf, 0, sizeof(buf));
    memcpy(buf, greeting, strlen(greeting) + 1);

    char *heap = (char *)malloc(64);
    memcpy(heap, buf, 64);
    puts(heap);
    free(heap);

    printf("sum=%d product=%d quotient=%d len=%lu\n", sum, product, quotient,
           strlen(buf));

    if (sum == 42 && product == 49 && quotient == 21) {
        puts("calc ok");
        return 7;
    }
    puts("calc BAD");
    return 1;
}
