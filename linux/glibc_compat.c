// Lets the AppImage run on distributions with a glibc older than 2.38.
//
// Newer glibc headers redirect these functions to C23 variants, which only differ
// in accepting binary numbers such as "0b101". Our C and C++ dependencies then
// need glibc 2.38, and the library does not load on Ubuntu 22.04 or Debian 12.
// Define the variants here, so that the linker does not take them from glibc.
// scripts/package-linux.sh links this file into libecashapp.so.

#include <stdarg.h>

// The asm labels avoid the same redirection in this file.
long old_strtol(const char *, char **, int) __asm__("strtol");
long long old_strtoll(const char *, char **, int) __asm__("strtoll");
unsigned long long old_strtoull(const char *, char **, int) __asm__("strtoull");
int old_vsscanf(const char *, const char *, va_list) __asm__("__isoc99_vsscanf");

long __isoc23_strtol(const char *s, char **end, int base) {
  return old_strtol(s, end, base);
}

long long __isoc23_strtoll(const char *s, char **end, int base) {
  return old_strtoll(s, end, base);
}

unsigned long long __isoc23_strtoull(const char *s, char **end, int base) {
  return old_strtoull(s, end, base);
}

int __isoc23_sscanf(const char *s, const char *format, ...) {
  va_list args;
  va_start(args, format);
  int result = old_vsscanf(s, format, args);
  va_end(args);
  return result;
}
