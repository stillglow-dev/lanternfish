/* Golden: every C definition form. */
#include <stdio.h>
#define MAX 8
#define SQUARE(x) ((x) * (x))

int global;
int initialized = 3;
static char *name = "a string";
int table[4];

struct point {
    int x;
    int *ptr;
    char buf[8];
};

union bits {
    int i;
};

enum mode { FAST, SLOW = 2 };

typedef struct point point_t;

int prototype(void);

int parse_config(void) {
    int local = 'c';
    return local;
}

#ifndef GUARD
#define GUARD
int guarded;
#endif
