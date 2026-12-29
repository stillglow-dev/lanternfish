// Golden: every Java definition form.
package golden;

import java.util.List;

/* block comment */
public class Defs {
    private int count;
    static final String NAME = "a string", OTHER = "b";

    public Defs() {}

    void method() {
        char c = 'x';
    }
}

interface Store {
    int SIZE = 3;
    int get();
}

enum Mode {
    FAST, SLOW;
}

record Point(int x, int y) {}

@interface Marker {
    String value();
}
