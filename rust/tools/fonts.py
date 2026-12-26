"""Fetch the original font families and their licenses in the isolated build directory."""
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import quote
from urllib.request import urlopen
import os
import time

REV = 'd50d12f162efc7bde4ce60f64b03949c56c9f317'
FAMILIES = ('Golos Text', 'JetBrains Mono', 'Unbounded', 'Exo 2', 'Rubik',
            'Comfortaa', 'Lora', 'VT323', 'Playfair Display', 'Geist')


def paths(family):
    short = family.replace(' ', '')
    return short.lower(), short + ('-Regular' if family == 'VT323' else '[wght]') + '.ttf'


def fetch(family):
    folder, file = paths(family)
    for name in (file, 'OFL.txt'):
        output = Path(os.environ['VRCAST_FONTS']) / folder / name
        output.parent.mkdir(exist_ok=True, parents=True)
        for attempt in range(6):
            try:
                with urlopen(f'https://raw.githubusercontent.com/google/fonts/{REV}/ofl/{folder}/{quote(name)}',
                             timeout=30) as response:
                    data = response.read()
                if name.endswith('.ttf'):
                    assert data.startswith(b'\x00\x01\x00\x00'), folder
                else:
                    assert b'OPEN FONT LICENSE' in data.upper(), folder
                output.write_bytes(data)
                break
            except Exception:
                if attempt == 5:
                    raise
                time.sleep(2 ** attempt)


if __name__ == '__main__':
    with ThreadPoolExecutor(2) as pool:
        list(pool.map(fetch, FAMILIES))
    print('Font families with licenses:', len(FAMILIES))
