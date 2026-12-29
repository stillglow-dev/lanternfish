# Golden: every Python definition form.
from os.path import join as j

MAX = 8
first, second = 1, 2


class Config:
    name = "a string"
    a, b = 1, 2

    def method(self):
        local = 1
        return f"x{local}y"


def parse_config():
    """docstring"""
    return 'single'


@decorator
def decorated():
    pass
