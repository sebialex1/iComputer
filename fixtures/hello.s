; iComputer/Wineglass phase-1 fixture — OUR OWN test program.
; Pure AArch64 assembly, no Apple SDK, no Apple binaries, no libc.
; Calls the imported `_write` symbol once (resolved by Wineglass to its
; explicit write stub), then returns 0 from _main.
;
; Rebuild (Linux, clang + ld64.lld):
;   clang --target=arm64-apple-ios12.0 -c fixtures/hello.s -o /tmp/hello.o
;   ld64.lld -arch arm64 -platform_version ios 12.0 12.0 -e _main \
;       -undefined dynamic_lookup -o fixtures/hello.macho /tmp/hello.o
; See fixtures/build_hello.sh.

    .text
    .globl _main
_main:
    stp x29, x30, [sp, #-16]!
    mov x29, sp
    mov x0, #1
    adrp x1, msg@PAGE
    add x1, x1, msg@PAGEOFF
    mov x2, #15
    bl _write
    mov x0, #0
    ldp x29, x30, [sp], #16
    ret

    .section __TEXT,__cstring,cstring_literals
msg:
    .ascii "hello from iOS\n"
    .byte 0
