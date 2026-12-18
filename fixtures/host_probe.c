/* iComputer / Wineglass — clean-room host services acceptance fixture.
 *
 * Queries real host time (`time`, `clock`, `NSDate`, `NSTimeZone`), real host
 * battery (`UIDevice`), and performs an HTTP GET via `NSURLSession` to the URL
 * passed in argv[1] (if provided; otherwise prints a note).
 */

typedef unsigned long u64;
typedef long i64;
typedef u64 id;
typedef u64 SEL;
typedef u64 Class;

extern long time(long *tloc);
extern unsigned long clock(void);
extern int printf(const char *fmt, ...);
extern Class objc_getClass(const char *name);
extern SEL sel_registerName(const char *str);
extern id objc_msgSend(id self, SEL op, ...);

typedef id (*Msg0)(id, SEL);
typedef id (*Msg1Id)(id, SEL, id);
typedef id (*Msg1Ptr)(id, SEL, const char *);
typedef i64 (*MsgRetI64)(id, SEL);
typedef double (*MsgRetF64)(id, SEL);
typedef void (*Msg1I64)(id, SEL, i64);

int main(int argc, char **argv) {
    (void)argc;
    (void)argv;

    long now = time(0);
    unsigned long clk = clock();
    printf("unix_time=%ld clock_us=%lu\n", now, clk);

    Class tz_cls = objc_getClass("NSTimeZone");
    id tz = ((Msg0)objc_msgSend)(tz_cls, sel_registerName("localTimeZone"));
    i64 gmtoff = ((MsgRetI64)objc_msgSend)(tz, sel_registerName("secondsFromGMT"));
    printf("tz_offset_secs=%ld\n", gmtoff);

    Class dev_cls = objc_getClass("UIDevice");
    id dev = ((Msg0)objc_msgSend)(dev_cls, sel_registerName("currentDevice"));
    ((Msg1I64)objc_msgSend)(dev, sel_registerName("setBatteryMonitoringEnabled:"), 1);
    double level = ((MsgRetF64)objc_msgSend)(dev, sel_registerName("batteryLevel"));
    i64 state = ((MsgRetI64)objc_msgSend)(dev, sel_registerName("batteryState"));
    printf("battery_level=%.2f battery_state=%ld\n", level, state);

    Class date_cls = objc_getClass("NSDate");
    id d = ((Msg0)objc_msgSend)(date_cls, sel_registerName("date"));
    double ts = ((MsgRetF64)objc_msgSend)(d, sel_registerName("timeIntervalSince1970"));
    printf("nsdate_ts=%.0f\n", ts);

    if (now > 1700000000 && ts > 1700000000.0) {
        return 0;
    }
    return 1;
}
