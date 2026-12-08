/*
 * Shared by the NVIDIA ABI probe's translation units (../layout.c, rmapi.c):
 * the macros that print one generated Rust item each. See ../layout.c.
 */
#ifndef FERRITE_NV_PROBE_H
#define FERRITE_NV_PROBE_H

#include <stdio.h>
#include <stddef.h>
#include <string.h>

#define SZ_u8  1
#define SZ_u16 2
#define SZ_i16 2
#define SZ_u32 4
#define SZ_i32 4
#define SZ_u64 8
#define SZ_ptr 8
#define RS_u8  "u8"
#define RS_u16 "u16"
#define RS_i16 "i16"
#define RS_u32 "u32"
#define RS_i32 "i32"
#define RS_u64 "u64"
#define RS_ptr "*mut c_void"
#define RS_usize "usize"

#define MEMBER(T, m) (((T *)0)->m)

#define F(name, ty, T, m) do {                                                  \
    _Static_assert(sizeof(MEMBER(T, m)) == SZ_##ty, name ": not " #ty " in the NVIDIA header"); \
    printf("pub const %s: Field<%s> = Field::new(%zu);\n", name, RS_##ty, (size_t)offsetof(T, m)); \
} while (0)
#define O(name, T, m) printf("pub const %s: usize = %zu;\n", name, (size_t)offsetof(T, m))
#define L(name, T, m) printf("pub const %s: usize = %zu;\n", name, sizeof(MEMBER(T, m)))
#define S(name, T)    printf("pub const %s: usize = %zu;\n", name, sizeof(T))
#define V(name, ty, e) printf("pub const %s: %s = %lld;\n", name, RS_##ty, (long long)(e))
#define FLAG(name, ty, T, fl, bf) do {                                           \
    static T s_;                                                                \
    unsigned long long v_ = 0;                                                  \
    _Static_assert(sizeof(s_.fl) <= sizeof(v_), name);                         \
    memset(&s_, 0, sizeof(s_));                                                 \
    s_.fl.bf = 1;                                                               \
    memcpy(&v_, &s_.fl, sizeof(s_.fl));                                         \
    printf("pub const %s: %s = %#llx;\n", name, RS_##ty, v_);                   \
} while (0)

void probe_rmapi(void);

#endif
