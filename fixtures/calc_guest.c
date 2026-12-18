/* iComputer / Wineglass — Real ARM64 Mach-O guest StandardCalculator app.
 *
 * Clean-room freestanding C targeting arm64-apple-ios12.0. ZERO Apple SDK,
 * ZERO private binaries, ZERO native preview fallback:
 *   - Registers a real Objective-C subclass (CalculatorViewController)
 *   - Installs a real ARM64 IMP method ("onButton:") via class_addMethod
 *   - Builds a real UIWindow, UIView, UILabel, and 19 UIButtons via objc_msgSend
 *   - Calls UIApplicationMain to hand control to the Vulkan window shell
 *   - Every tap runs `on_button_tap` inside the guest ARM64 CPU, computes
 *     IEEE-754 double arithmetic in guest code, and updates the UILabel via
 *     objc_msgSend(label, "setText:", NSString).
 */

typedef unsigned long u64;
typedef long i64;
typedef u64 id;
typedef u64 SEL;
typedef u64 Class;
typedef double CGFloat;

typedef struct {
    CGFloat x;
    CGFloat y;
    CGFloat width;
    CGFloat height;
} CGRect;

extern Class objc_getClass(const char *name);
extern Class objc_allocateClassPair(Class superclass, const char *name, u64 extra);
extern void objc_registerClassPair(Class cls);
extern int class_addMethod(Class cls, SEL name, void *imp, const char *types);
extern SEL sel_registerName(const char *str);
extern int UIApplicationMain(int argc, char **argv, id principal, id delegate);
extern int snprintf(char *dst, u64 cap, const char *fmt, ...);
extern u64 strlen(const char *s);
extern double strtod(const char *s, char **endptr);
extern double fabs(double x);
extern double trunc(double x);
extern int puts(const char *s);

/* Explicit variadic/typed objc_msgSend externs (ARM64 AAPCS64 matches ABI). */
extern id objc_msgSend(id self, SEL op, ...);
typedef id (*Msg0)(id, SEL);
typedef id (*Msg1Id)(id, SEL, id);
typedef id (*Msg1Ptr)(id, SEL, const char *);
typedef id (*Msg1I64)(id, SEL, i64);
typedef id (*Msg1F64)(id, SEL, CGFloat);
typedef id (*Msg1Rect)(id, SEL, CGRect);
typedef void (*Msg2IdI64)(id, SEL, id, i64);
typedef void (*Msg3Target)(id, SEL, id, SEL, u64);
typedef i64 (*MsgRetI64)(id, SEL);

/* Button tags */
enum {
    TAG_CLEAR   = 100,
    TAG_SIGN    = 101,
    TAG_PERCENT = 102,
    TAG_DIV     = 103,
    TAG_MUL     = 104,
    TAG_SUB     = 105,
    TAG_ADD     = 106,
    TAG_DOT     = 107,
    TAG_EQ      = 108,
};

/* Guest app state (lives inside guest __DATA segment). */
static id g_label = 0;
static id g_nsstring_cls = 0;
static SEL g_sel_str = 0;
static SEL g_sel_set_text = 0;
static SEL g_sel_tag = 0;

static char g_display[64];
static double g_acc = 0.0;
static int g_has_acc = 0;
static int g_pending_op = 0; /* 0=none, TAG_ADD/SUB/MUL/DIV */
static int g_entering = 0;
static int g_error = 0;

static void update_label(const char *text) {
    id ns = ((Msg1Ptr)objc_msgSend)(g_nsstring_cls, g_sel_str, text);
    ((Msg1Id)objc_msgSend)(g_label, g_sel_set_text, ns);
}

static void copy_str(char *dst, const char *src) {
    int i = 0;
    while (src[i] && i < 62) {
        dst[i] = src[i];
        i++;
    }
    dst[i] = 0;
}

static int count_digits(const char *s) {
    int n = 0;
    for (int i = 0; s[i]; i++) {
        if (s[i] >= '0' && s[i] <= '9') n++;
    }
    return n;
}

static int has_dot(const char *s) {
    for (int i = 0; s[i]; i++) {
        if (s[i] == '.') return 1;
    }
    return 0;
}

static void format_number(double v, char *out) {
    if (v == 0.0) {
        copy_str(out, "0");
        return;
    }
    double t = trunc(v);
    if (v == t && fabs(v) < 1e14) {
        snprintf(out, 64, "%ld", (long)t);
        return;
    }
    snprintf(out, 64, "%.8f", v);
    int len = (int)strlen(out);
    while (len > 0 && has_dot(out) && out[len - 1] == '0') {
        out[--len] = 0;
    }
    if (len > 0 && out[len - 1] == '.') {
        out[--len] = 0;
    }
}

static void reset_calc(void) {
    copy_str(g_display, "0");
    g_acc = 0.0;
    g_has_acc = 0;
    g_pending_op = 0;
    g_entering = 0;
    g_error = 0;
}

static void commit_pending(void) {
    if (!g_has_acc || g_pending_op == 0) return;
    double rhs = strtod(g_display, 0);
    if (g_pending_op == TAG_DIV && rhs == 0.0) {
        copy_str(g_display, "Error");
        g_error = 1;
        g_entering = 0;
        g_has_acc = 0;
        g_pending_op = 0;
        return;
    }
    double r = rhs;
    if (g_pending_op == TAG_ADD) r = g_acc + rhs;
    else if (g_pending_op == TAG_SUB) r = g_acc - rhs;
    else if (g_pending_op == TAG_MUL) r = g_acc * rhs;
    else if (g_pending_op == TAG_DIV) r = g_acc / rhs;
    format_number(r, g_display);
    g_acc = r;
}

/* Real guest ARM64 ObjC action method: -(void)onButton:(UIButton *)sender */
static void on_button_tap(id self, SEL _cmd, id sender) {
    (void)self;
    (void)_cmd;
    i64 tag = ((MsgRetI64)objc_msgSend)(sender, g_sel_tag);

    if (g_error && tag != TAG_CLEAR) {
        return;
    }

    if (tag == TAG_CLEAR) {
        reset_calc();
        update_label(g_display);
        return;
    }

    if (tag >= 0 && tag <= 9) {
        char d = (char)('0' + tag);
        if (!g_entering) {
            g_display[0] = d;
            g_display[1] = 0;
            g_entering = 1;
        } else if (g_display[0] == '0' && g_display[1] == 0) {
            g_display[0] = d;
        } else if (g_display[0] == '-' && g_display[1] == '0' && g_display[2] == 0) {
            g_display[1] = d;
        } else if (count_digits(g_display) < 9) {
            int len = (int)strlen(g_display);
            if (len < 62) {
                g_display[len] = d;
                g_display[len + 1] = 0;
            }
        }
        update_label(g_display);
        return;
    }

    if (tag == TAG_DOT) {
        if (!g_entering) {
            copy_str(g_display, "0.");
            g_entering = 1;
        } else if (!has_dot(g_display)) {
            int len = (int)strlen(g_display);
            if (len < 62) {
                g_display[len] = '.';
                g_display[len + 1] = 0;
            }
        }
        update_label(g_display);
        return;
    }

    if (tag == TAG_SIGN) {
        double v = strtod(g_display, 0);
        format_number(-v, g_display);
        g_entering = 1;
        update_label(g_display);
        return;
    }

    if (tag == TAG_PERCENT) {
        double v = strtod(g_display, 0);
        format_number(v / 100.0, g_display);
        g_entering = 1;
        update_label(g_display);
        return;
    }

    if (tag == TAG_ADD || tag == TAG_SUB || tag == TAG_MUL || tag == TAG_DIV) {
        commit_pending();
        if (g_error) {
            update_label(g_display);
            return;
        }
        g_acc = strtod(g_display, 0);
        g_has_acc = 1;
        g_pending_op = (int)tag;
        g_entering = 0;
        update_label(g_display);
        return;
    }

    if (tag == TAG_EQ) {
        commit_pending();
        g_pending_op = 0;
        g_has_acc = 0;
        g_entering = 0;
        update_label(g_display);
        return;
    }
}

static id make_button(
    id vc,
    id parent_view,
    const char *title,
    int tag,
    CGRect frame,
    id bg_color,
    id text_color,
    double font_size,
    int align_left,
    Class btn_cls,
    SEL sel_btn_type,
    SEL sel_set_frame,
    SEL sel_set_bg,
    SEL sel_set_title,
    SEL sel_set_title_col,
    SEL sel_set_font,
    SEL sel_set_align,
    SEL sel_set_tag,
    SEL sel_layer,
    SEL sel_set_radius,
    SEL sel_add_target,
    SEL sel_on_btn,
    SEL sel_add_sub,
    Class font_cls,
    SEL sel_sys_font
) {
    id btn = ((Msg1I64)objc_msgSend)(btn_cls, sel_btn_type, 0);
    ((Msg1Rect)objc_msgSend)(btn, sel_set_frame, frame);
    ((Msg1Id)objc_msgSend)(btn, sel_set_bg, bg_color);
    id ns_title = ((Msg1Ptr)objc_msgSend)(g_nsstring_cls, g_sel_str, title);
    ((Msg2IdI64)objc_msgSend)(btn, sel_set_title, ns_title, 0);
    ((Msg2IdI64)objc_msgSend)(btn, sel_set_title_col, text_color, 0);
    id font = ((Msg1F64)objc_msgSend)(font_cls, sel_sys_font, font_size);
    ((Msg1Id)objc_msgSend)(btn, sel_set_font, font);
    ((Msg1I64)objc_msgSend)(btn, sel_set_align, align_left ? 0 : 1);
    ((Msg1I64)objc_msgSend)(btn, sel_set_tag, tag);
    id layer = ((Msg0)objc_msgSend)(btn, sel_layer);
    ((Msg1F64)objc_msgSend)(layer, sel_set_radius, frame.height * 0.5);
    /* UIControlEventTouchUpInside = 1 << 6 = 64 */
    ((Msg3Target)objc_msgSend)(btn, sel_add_target, vc, sel_on_btn, 64);
    ((Msg1Id)objc_msgSend)(parent_view, sel_add_sub, btn);
    return btn;
}

typedef struct {
    const char *title;
    int tag;
    int row;
    int col;
    int span;
    int kind; /* 0=digit, 1=top fn, 2=op */
} BtnSpec;

static const BtnSpec kButtons[19] = {
    { "AC", TAG_CLEAR,   0, 0, 1, 1 },
    { "\xc2\xb1", TAG_SIGN, 0, 1, 1, 1 }, /* ± */
    { "%",  TAG_PERCENT, 0, 2, 1, 1 },
    { "\xc3\xb7", TAG_DIV,  0, 3, 1, 2 }, /* ÷ */

    { "7", 7, 1, 0, 1, 0 },
    { "8", 8, 1, 1, 1, 0 },
    { "9", 9, 1, 2, 1, 0 },
    { "\xc3\x97", TAG_MUL, 1, 3, 1, 2 }, /* × */

    { "4", 4, 2, 0, 1, 0 },
    { "5", 5, 2, 1, 1, 0 },
    { "6", 6, 2, 2, 1, 0 },
    { "\xe2\x88\x92", TAG_SUB, 2, 3, 1, 2 }, /* − */

    { "1", 1, 3, 0, 1, 0 },
    { "2", 2, 3, 1, 1, 0 },
    { "3", 3, 3, 2, 1, 0 },
    { "+", TAG_ADD, 3, 3, 1, 2 },

    { "0", 0,       4, 0, 2, 0 },
    { ".", TAG_DOT, 4, 2, 1, 0 },
    { "=", TAG_EQ,  4, 3, 1, 2 },
};

int main(int argc, char **argv) {
    reset_calc();

    g_nsstring_cls = objc_getClass("NSString");
    g_sel_str = sel_registerName("stringWithUTF8String:");
    g_sel_set_text = sel_registerName("setText:");
    g_sel_tag = sel_registerName("tag");

    Class color_cls = objc_getClass("UIColor");
    Class font_cls = objc_getClass("UIFont");
    Class win_cls = objc_getClass("UIWindow");
    Class vc_base = objc_getClass("UIViewController");
    Class lbl_cls = objc_getClass("UILabel");
    Class btn_cls = objc_getClass("UIButton");

    SEL sel_alloc = sel_registerName("alloc");
    SEL sel_init = sel_registerName("init");
    SEL sel_init_frame = sel_registerName("initWithFrame:");
    SEL sel_set_frame = sel_registerName("setFrame:");
    SEL sel_set_bg = sel_registerName("setBackgroundColor:");
    SEL sel_set_title = sel_registerName("setTitle:forState:");
    SEL sel_set_title_col = sel_registerName("setTitleColor:forState:");
    SEL sel_set_text_col = sel_registerName("setTextColor:");
    SEL sel_set_font = sel_registerName("setFont:");
    SEL sel_set_align = sel_registerName("setTextAlignment:");
    SEL sel_set_tag = sel_registerName("setTag:");
    SEL sel_layer = sel_registerName("layer");
    SEL sel_set_radius = sel_registerName("setCornerRadius:");
    SEL sel_add_target = sel_registerName("addTarget:action:forControlEvents:");
    SEL sel_add_sub = sel_registerName("addSubview:");
    SEL sel_view = sel_registerName("view");
    SEL sel_set_root = sel_registerName("setRootViewController:");
    SEL sel_make_key = sel_registerName("makeKeyAndVisible");
    SEL sel_sys_font = sel_registerName("systemFontOfSize:");
    SEL sel_btn_type = sel_registerName("buttonWithType:");
    SEL sel_on_btn = sel_registerName("onButton:");

    /* Register custom Objective-C subclass with real ARM64 IMP. */
    Class vc_cls = objc_allocateClassPair(vc_base, "CalculatorViewController", 0);
    class_addMethod(vc_cls, sel_on_btn, (void *)on_button_tap, "v@:@");
    objc_registerClassPair(vc_cls);

    id black = ((Msg0)objc_msgSend)(color_cls, sel_registerName("blackColor"));
    id white = ((Msg0)objc_msgSend)(color_cls, sel_registerName("whiteColor"));
    id orange = ((Msg0)objc_msgSend)(color_cls, sel_registerName("orangeColor"));
    id dark_gray = ((Msg0)objc_msgSend)(color_cls, sel_registerName("darkGrayColor"));
    id light_gray = ((Msg0)objc_msgSend)(color_cls, sel_registerName("lightGrayColor"));

    CGRect screen = { 0.0, 0.0, 390.0, 844.0 };
    id window = ((Msg0)objc_msgSend)(win_cls, sel_alloc);
    window = ((Msg1Rect)objc_msgSend)(window, sel_init_frame, screen);
    ((Msg1Id)objc_msgSend)(window, sel_set_bg, black);

    id vc = ((Msg0)objc_msgSend)(vc_cls, sel_alloc);
    vc = ((Msg0)objc_msgSend)(vc, sel_init);
    id root_view = ((Msg0)objc_msgSend)(vc, sel_view);
    ((Msg1Id)objc_msgSend)(root_view, sel_set_bg, black);

    /* Exact iOS Calculator geometry inside 390x844 logical points. */
    double side_pad = 16.0;
    double gap = 12.0;
    double btn_d = (390.0 - side_pad * 2.0 - gap * 3.0) / 4.0;
    double keypad_h = btn_d * 5.0 + gap * 4.0;
    double keypad_top = 844.0 - 40.0 - keypad_h;

    /* Display UILabel */
    CGRect lbl_frame = { side_pad, keypad_top - 110.0, 390.0 - side_pad * 2.0 - 6.0, 96.0 };
    g_label = ((Msg0)objc_msgSend)(lbl_cls, sel_alloc);
    g_label = ((Msg1Rect)objc_msgSend)(g_label, sel_init_frame, lbl_frame);
    ((Msg1Id)objc_msgSend)(g_label, sel_set_text_col, white);
    id disp_font = ((Msg1F64)objc_msgSend)(font_cls, sel_sys_font, 80.0);
    ((Msg1Id)objc_msgSend)(g_label, sel_set_font, disp_font);
    ((Msg1I64)objc_msgSend)(g_label, sel_set_align, 2); /* NSTextAlignmentRight */
    ((Msg1Id)objc_msgSend)(root_view, sel_add_sub, g_label);
    update_label(g_display);

    /* Build all 19 real UIButtons */
    for (int i = 0; i < 19; i++) {
        BtnSpec s = kButtons[i];
        double w = (s.span == 2) ? (btn_d * 2.0 + gap) : btn_d;
        CGRect f = {
            side_pad + (double)s.col * (btn_d + gap),
            keypad_top + (double)s.row * (btn_d + gap),
            w,
            btn_d
        };
        id bg = dark_gray;
        id tc = white;
        double fs = 34.0;
        if (s.kind == 1) {
            bg = light_gray;
            tc = black;
            fs = (s.tag == TAG_CLEAR) ? 28.0 : 34.0;
        } else if (s.kind == 2) {
            bg = orange;
            tc = white;
            fs = 38.0;
        }
        make_button(
            vc, root_view, s.title, s.tag, f, bg, tc, fs, (s.span == 2),
            btn_cls, sel_btn_type, sel_set_frame, sel_set_bg, sel_set_title,
            sel_set_title_col, sel_set_font, sel_set_align, sel_set_tag,
            sel_layer, sel_set_radius, sel_add_target, sel_on_btn, sel_add_sub,
            font_cls, sel_sys_font
        );
    }

    ((Msg1Id)objc_msgSend)(window, sel_set_root, vc);
    ((Msg0)objc_msgSend)(window, sel_make_key);
    puts("StandardCalculator guest UIKit window initialized");

    return UIApplicationMain(argc, argv, 0, 0);
}
