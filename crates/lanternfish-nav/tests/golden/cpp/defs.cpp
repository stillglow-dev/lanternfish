// Golden: every C++ definition form.
#include <string>
#define MAX 8

namespace ns {
int counter = 0;

class Widget {
public:
    int size;
    void draw();
};

using Name = std::string;

void Widget::draw() {}
}

struct point {
    int x;
};

enum class Mode { Fast, Slow };

int parse_config() {
    auto raw = R"(raw string)";
    return 0;
}

template <typename T> class Box {};

namespace outer::inner {
class Deep {
public:
    ~Deep() {}
};
}

void outer::inner::deep() {}

void outer::inner::Deep::reset() {}

template <class T> void Box<T>::put() {}

outer::inner::Deep::~Deep() {}

Widget::~Widget() {}

std::string ns::Widget::name() const { return "w"; }
