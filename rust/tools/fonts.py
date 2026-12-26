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
    if family in ('Golos Text', 'JetBrains Mono'):
        from fontTools.ttLib import TTFont
        from fontTools.varLib.instancer import instantiateVariableFont
        # Some backends only select a variable font's default face. Supply
        # separate faces at the weights used by the original stylesheet.
        original = Path(os.environ['VRCAST_FONTS']) / folder / file
        for weight, style in [(400,'Regular'), (500,'Medium'), (600,'SemiBold'), (700,'Bold')]:
            font = TTFont(original)
            instantiateVariableFont(font, {'wght': weight}, inplace=True)
            names = font['name']
            for record in list(names.names):
                field = {1:family, 2:style, 4:f'{family} {style}',
                         6:family.replace(' ','')+'-'+style, 16:family, 17:style}.get(record.nameID)
                if field:
                    names.setName(field, record.nameID, record.platformID, record.platEncID, record.langID)
            font['OS/2'].usWeightClass = weight
            font['OS/2'].fsSelection = (font['OS/2'].fsSelection & ~96) | (32 if weight == 700 else 64 if weight == 400 else 0)
            font['head'].macStyle = (font['head'].macStyle & ~1) | int(weight == 700)
            font.recalcTimestamp = False
            font.save(original.with_name(f'{weight}.ttf'))


if __name__ == '__main__':
    with ThreadPoolExecutor(2) as pool:
        list(pool.map(fetch, FAMILIES))
    print('Font families with licenses:', len(FAMILIES))
