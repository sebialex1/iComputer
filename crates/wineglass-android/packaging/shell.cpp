// Stable Wineglass shell library (libwineglass_android.so in the APK).
//
// The shell is the only native code that must live in the APK: NativeActivity
// loads it by name, and it forwards ANativeActivity_onCreate to the engine
// library. The engine (libwineglass_engine.so, also bundled in the APK as the
// fallback) carries everything that changes during development.
//
// Development hot swap: when an ENABLE_HOT marker plus a payload and its
// .sha256 sidecar exist in the app-specific external files directory
// (pushed there by `scripts/dev-cycle.sh hot` over adb, which needs no app
// permissions), the shell verifies the hash, loads the payload from a sealed
// memfd via android_dlopen_ext(ANDROID_DLEXT_USE_LIBRARY_FD) — falling back
// to a copy in internal storage + dlopen — checks its ABI version, registers
// the activity's native methods, and forwards onCreate to it. Any failure at
// any step falls back to the bundled engine in the APK lib directory.
//
// Release safety: user devices never have the marker/payload, so the bundled
// engine always runs. The hot channel is inert unless a developer with adb
// access deliberately plants a hash-matching payload.

#include <android/native_activity.h>
#include <android/dlext.h>
#include <android/log.h>
#include <dlfcn.h>
#include <jni.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

#ifndef MFD_CLOEXEC
#define MFD_CLOEXEC 0x0001U
#endif

namespace {

const char* TAG = "WineglassShell";
constexpr uint32_t kEngineAbiVersion = 1;

void log_info(const std::string& msg) {
    __android_log_print(ANDROID_LOG_INFO, TAG, "%s", msg.c_str());
}

// ---- SHA-256 (one-shot over the payload bytes; FIPS 180-4) ----------------

struct Sha256 {
    uint32_t state[8];
    uint64_t bitlen = 0;
    uint8_t data[64] = {};
    uint32_t datalen = 0;

    void transform(const uint8_t* m) {
        static const uint32_t k[64] = {
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        };
        uint32_t w[64];
        for (int i = 0; i < 16; ++i) {
            w[i] = (uint32_t(m[i * 4]) << 24) | (uint32_t(m[i * 4 + 1]) << 16) |
                   (uint32_t(m[i * 4 + 2]) << 8) | uint32_t(m[i * 4 + 3]);
        }
        for (int i = 16; i < 64; ++i) {
            uint32_t x = w[i - 15];
            uint32_t s1 = ((x >> 7) | (x << 25)) ^ ((x >> 18) | (x << 14)) ^ (x >> 3);
            x = w[i - 2];
            uint32_t s2 = ((x >> 17) | (x << 15)) ^ ((x >> 19) | (x << 13)) ^ (x >> 10);
            w[i] = w[i - 16] + s1 + w[i - 7] + s2;
        }
        uint32_t a = state[0], b = state[1], c = state[2], d = state[3];
        uint32_t e = state[4], f = state[5], g = state[6], h = state[7];
        for (int i = 0; i < 64; ++i) {
            uint32_t s1 = ((e >> 6) | (e << 26)) ^ ((e >> 11) | (e << 21)) ^ ((e >> 25) | (e << 7));
            uint32_t ch = (e & f) ^ (~e & g);
            uint32_t t1 = h + s1 + ch + k[i] + w[i];
            uint32_t s0 = ((a >> 2) | (a << 30)) ^ ((a >> 13) | (a << 19)) ^ ((a >> 22) | (a << 10));
            uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
            uint32_t t2 = s0 + maj;
            h = g; g = f; f = e; e = d + t1; d = c; c = b; b = a; a = t1 + t2;
        }
        state[0] += a; state[1] += b; state[2] += c; state[3] += d;
        state[4] += e; state[5] += f; state[6] += g; state[7] += h;
    }

    // The input parameter must not be named `data`: it shadows the 64-byte
    // block buffer, and transform(data) would then hash the caller's buffer
    // instead of the block. That bug made every multi-block input (i.e. any
    // real payload) hash wrong while small inputs still passed.
    void update(const uint8_t* input, size_t len) {
        for (size_t i = 0; i < len; ++i) {
            this->data[datalen] = input[i];
            datalen++;
            if (datalen == 64) {
                transform(this->data);
                bitlen += 512;
                datalen = 0;
            }
        }
    }

    void finish(uint8_t hash[32]) {
        uint32_t i = datalen;
        if (datalen < 56) {
            data[i++] = 0x80;
            while (i < 56) data[i++] = 0x00;
        } else {
            data[i++] = 0x80;
            while (i < 64) data[i++] = 0x00;
            transform(this->data);
            memset(data, 0, 56);
        }
        bitlen += datalen * 8;
        data[63] = uint8_t(bitlen);
        data[62] = uint8_t(bitlen >> 8);
        data[61] = uint8_t(bitlen >> 16);
        data[60] = uint8_t(bitlen >> 24);
        data[59] = uint8_t(bitlen >> 32);
        data[58] = uint8_t(bitlen >> 40);
        data[57] = uint8_t(bitlen >> 48);
        data[56] = uint8_t(bitlen >> 56);
        transform(this->data);
        for (i = 0; i < 4; ++i) {
            for (uint32_t j = 0; j < 8; ++j) {
                hash[i + (j * 4)] = uint8_t((state[j] >> (24 - i * 8)) & 0x000000ff);
            }
        }
    }
};

std::string sha256_hex(const std::string& bytes) {
    Sha256 ctx;
    ctx.state[0] = 0x6a09e667; ctx.state[1] = 0xbb67ae85; ctx.state[2] = 0x3c6ef372;
    ctx.state[3] = 0xa54ff53a; ctx.state[4] = 0x510e527f; ctx.state[5] = 0x9b05688c;
    ctx.state[6] = 0x1f83d9ab; ctx.state[7] = 0x5be0cd19;
    ctx.update(reinterpret_cast<const uint8_t*>(bytes.data()), bytes.size());
    uint8_t hash[32];
    ctx.finish(hash);
    static const char* hex = "0123456789abcdef";
    std::string out;
    out.reserve(64);
    for (uint8_t b : hash) {
        out.push_back(hex[b >> 4]);
        out.push_back(hex[b & 0x0f]);
    }
    return out;
}

// ---- file helpers ----------------------------------------------------------

std::string read_file(const std::string& path) {
    FILE* f = fopen(path.c_str(), "rb");
    if (!f) return {};
    std::string out;
    char buf[16384];
    size_t n;
    while ((n = fread(buf, 1, sizeof(buf), f)) > 0) out.append(buf, n);
    fclose(f);
    return out;
}

bool write_file(const std::string& path, const std::string& bytes) {
    FILE* f = fopen(path.c_str(), "wb");
    if (!f) return false;
    bool ok = fwrite(bytes.data(), 1, bytes.size(), f) == bytes.size();
    fclose(f);
    return ok;
}

std::string trim(const std::string& s) {
    size_t a = s.find_first_not_of(" \t\r\n");
    if (a == std::string::npos) return {};
    size_t b = s.find_last_not_of(" \t\r\n");
    return s.substr(a, b - a + 1);
}

std::string to_lower(std::string s) {
    for (char& c : s) {
        if (c >= 'A' && c <= 'Z') c = char(c - 'A' + 'a');
    }
    return s;
}

// ---- engine loading --------------------------------------------------------

using AbiFn = uint32_t (*)();
using BuildIdFn = const char* (*)();
using RegisterNativesFn = jint (*)(JavaVM*, jobject);
using OnCreateFn = void (*)(ANativeActivity*, void*, size_t);

bool verify_engine(void* handle, std::string& build_id) {
    auto abi = reinterpret_cast<AbiFn>(dlsym(handle, "wineglass_engine_abi_version"));
    if (!abi) {
        log_info("engine missing wineglass_engine_abi_version");
        return false;
    }
    uint32_t version = abi();
    if (version != kEngineAbiVersion) {
        log_info("engine ABI mismatch: got " + std::to_string(version));
        return false;
    }
    auto bid = reinterpret_cast<BuildIdFn>(dlsym(handle, "wineglass_engine_build_id"));
    build_id = bid ? bid() : "unknown";
    return true;
}

// Registers natives and forwards onCreate. Returns false (without calling
// onCreate) when the payload cannot provide either entry point.
bool start_engine(void* handle, ANativeActivity* activity, void* saved, size_t saved_size,
                  const std::string& source_desc) {
    std::string build_id;
    if (!verify_engine(handle, build_id)) return false;
    auto reg = reinterpret_cast<RegisterNativesFn>(dlsym(handle, "wineglass_engine_register_natives"));
    if (reg) {
        jint rc = reg(activity->vm, activity->clazz);
        log_info("register_natives rc=" + std::to_string(rc) + " source=" + source_desc +
                 " build_id=" + build_id);
        if (rc != 0) return false;
    }
    auto on_create = reinterpret_cast<OnCreateFn>(dlsym(handle, "ANativeActivity_onCreate"));
    if (!on_create) {
        log_info("engine missing ANativeActivity_onCreate source=" + source_desc);
        return false;
    }
    log_info("starting engine source=" + source_desc + " build_id=" + build_id);
    on_create(activity, saved, saved_size);
    return true;
}

bool try_hot_payload(ANativeActivity* activity, void* saved, size_t saved_size) {
    if (!activity->externalDataPath) return false;
    std::string dir = std::string(activity->externalDataPath) + "/payload";
    std::string marker = dir + "/ENABLE_HOT";
    if (access(marker.c_str(), F_OK) != 0) return false;
    std::string payload_path = dir + "/libwineglass_engine.so";
    std::string bytes = read_file(payload_path);
    std::string expected = to_lower(trim(read_file(payload_path + ".sha256")));
    if (bytes.empty() || expected.empty()) {
        log_info("hot payload missing/unreadable at " + payload_path);
        return false;
    }
    std::string actual = sha256_hex(bytes);
    if (actual != expected) {
        log_info("hot payload hash mismatch: expected " + expected + " got " + actual);
        return false;
    }
    log_info("hot payload hash ok sha256=" + actual);
    // Primary: memfd + android_dlopen_ext(USE_LIBRARY_FD).
    int fd = static_cast<int>(syscall(SYS_memfd_create, "wineglass_engine", MFD_CLOEXEC));
    if (fd >= 0) {
        size_t off = 0;
        while (off < bytes.size()) {
            ssize_t w = write(fd, bytes.data() + off, bytes.size() - off);
            if (w <= 0) break;
            off += static_cast<size_t>(w);
        }
        if (off == bytes.size()) {
            android_dlextinfo info{};
            info.flags = ANDROID_DLEXT_USE_LIBRARY_FD;
            info.library_fd = fd;
            void* handle = android_dlopen_ext("libwineglass_engine.so", RTLD_NOW, &info);
            if (handle) {
                // Deliberately leak fd: the linker may keep pages referenced.
                return start_engine(handle, activity, saved, saved_size,
                                      "hot-memfd sha256=" + actual);
            }
            log_info(std::string("hot memfd dlopen failed: ") + (dlerror() ? dlerror() : "?"));
        }
        close(fd);
    }
    // Fallback: copy into internal storage and dlopen by path.
    std::string internal_dir =
        std::string(activity->internalDataPath ? activity->internalDataPath : "") + "/payload";
    if (!internal_dir.empty()) {
        mkdir(internal_dir.c_str(), 0700);
        std::string internal_path = internal_dir + "/libwineglass_engine.so";
        if (write_file(internal_path, bytes)) {
            void* handle = dlopen(internal_path.c_str(), RTLD_NOW);
            if (handle) {
                return start_engine(handle, activity, saved, saved_size,
                                      "hot-internal sha256=" + actual);
            }
            log_info(std::string("hot internal dlopen failed: ") +
                     (dlerror() ? dlerror() : "?"));
        }
    }
    return false;
}

bool try_bundled(ANativeActivity* activity, void* saved, size_t saved_size) {
    Dl_info info{};
    if (!dladdr(reinterpret_cast<void*>(&ANativeActivity_onCreate), &info) || !info.dli_fname) {
        return false;
    }
    std::string self_path(info.dli_fname);
    size_t slash = self_path.find_last_of('/');
    if (slash == std::string::npos) return false;
    std::string path = self_path.substr(0, slash + 1) + "libwineglass_engine.so";
    void* handle = dlopen(path.c_str(), RTLD_NOW);
    if (!handle) {
        log_info(std::string("bundled dlopen failed: ") + (dlerror() ? dlerror() : "?"));
        return false;
    }
    return start_engine(handle, activity, saved, saved_size, "bundled");
}

}  // namespace

extern "C" void ANativeActivity_onCreate(ANativeActivity* activity, void* saved_state,
                                         size_t saved_state_size) {
    log_info("ANativeActivity_onCreate entered");
    if (try_hot_payload(activity, saved_state, saved_state_size)) return;
    if (try_bundled(activity, saved_state, saved_state_size)) return;
    __android_log_print(ANDROID_LOG_ERROR, TAG, "no engine could be started; activity will be inert");
}

extern "C" jint JNI_OnLoad(JavaVM*, void*) {
    return JNI_VERSION_1_6;
}
