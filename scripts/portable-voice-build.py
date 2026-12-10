#!/usr/bin/env python3
"""Portable release ISA contract for the statically linked Whisper CPU backend.

whisper-rs-sys forwards GGML_* into CMake but does not track these variables
for Cargo invalidation. A successful check of the actual generated cache and
flags is mandatory; changing the environment alone is insufficient.
"""
import argparse
import json
from pathlib import Path
import re

OPTIONAL_X86 = ('SSE42', 'AVX', 'AVX2', 'AVX_VNNI', 'AVX512', 'AVX512_VBMI',
                'AVX512_VNNI', 'AVX512_BF16', 'FMA', 'F16C', 'BMI2',
                'AMX_TILE', 'AMX_INT8', 'AMX_BF16')
TARGETS = ('x86_64-unknown-linux-gnu', 'aarch64-unknown-linux-gnu',
           'x86_64-apple-darwin', 'aarch64-apple-darwin')


def environment(target):
    if target not in TARGETS:
        raise ValueError('A supported native release target is required')
    values = {'GGML_NATIVE': 'OFF', **{'GGML_' + key: 'OFF' for key in OPTIONAL_X86}}
    if target.startswith('aarch64-'):
        values['GGML_CPU_ARM_ARCH'] = 'armv8-a'
    return values


def check_build(root, target):
    expected = environment(target)
    caches = sorted(Path(root).glob('whisper-rs-sys-*/out/build/CMakeCache.txt'))
    if not caches:
        raise ValueError('No built Whisper CMake cache was found; portability is unverified')
    reports = []
    for cache in caches:
        values = {}
        for line in cache.read_text().splitlines():
            match = re.match(r'([^:#/]+):[^=]+=(.*)$', line)
            if match:
                values[match[1]] = match[2]
        for name, value in expected.items():
            if values.get(name) != value:
                raise ValueError('Built Whisper does not satisfy ' + name + '=' + value +
                                 '; invalidate only whisper-rs-sys in this CLI target and rebuild')
        checked_flags = 0
        flags_texts = [flags.read_text() for flags in cache.parent.rglob('flags.make')
                       if flags.parent.name.startswith('ggml-cpu')]
        compile_commands = cache.parent / 'compile_commands.json'
        if compile_commands.is_file():
            flags_texts += [entry.get('command', ' '.join(entry.get('arguments', [])))
                            for entry in json.loads(compile_commands.read_text())
                            if 'ggml-cpu' in entry.get('file', '')]
        for text in flags_texts:
            if re.search(r'-(?:march|mcpu)=native\b|-m(?:amx|avx|fma|f16c|bmi2|sse4)', text):
                raise ValueError('Built Whisper still contains host-specific/optional CPU flags')
            checked_flags += 1
        if not checked_flags:
            raise ValueError('No actual Whisper CPU compiler flags were found')
        reports.append({'cache': str(cache), 'flags_files_checked': checked_flags,
                        'required': expected, 'portable_cpu_flags_verified': True})
    return reports


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--target', choices=TARGETS, required=True)
    parser.add_argument('--env-file', type=Path)
    parser.add_argument('--check-build-root', type=Path)
    parser.add_argument('--report', type=Path)
    args = parser.parse_args()
    if args.env_file:
        with args.env_file.open('a') as output:
            for key, value in environment(args.target).items():
                output.write(key + '=' + value + '\n')
    result = {'target': args.target, 'baseline': 'ARMv8-a' if args.target.startswith('aarch64')
              else 'x86-64 baseline (no optional AVX/AMX requirement)'}
    if args.check_build_root:
        result['builds'] = check_build(args.check_build_root, args.target)
    if args.report:
        args.report.write_text(json.dumps(result, indent=2) + '\n')
    print(json.dumps(result))


if __name__ == '__main__':
    main()
