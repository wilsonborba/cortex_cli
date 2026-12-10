#!/usr/bin/env python3
"""Run the exact packaged executable's offline ASR worker on synthetic speech.
Only --download-model permits a pinned model download; no audio goes online.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import time
import urllib.request
import wave

MODEL = 'ggml-small-q5_1.bin'
REVISION = '87cd18b47b941d2f65d09981dad23bb7d0481c77'
DIGEST = 'ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb'
MODEL_BYTES = 190085487


def digest(path):
    value = hashlib.sha256()
    with path.open('rb') as source:
        for block in iter(lambda: source.read(1024 * 1024), b''):
            value.update(block)
    return value.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', required=True, type=Path)
    parser.add_argument('--cache-dir', type=Path, help='Linux XDG cache root; macOS uses its existing native cache')
    parser.add_argument('--fixture', type=Path,
                        default=Path(__file__).resolve().parents[1] / 'tests/fixtures/voice/synthetic-routing.wav')
    parser.add_argument('--download-model', action='store_true')
    parser.add_argument('--report', required=True, type=Path)
    args = parser.parse_args()
    cache_root = (args.cache_dir or Path(os.environ['RUNNER_TEMP']) / 'cortex-voice-qa-cache'
                  if args.cache_dir or os.environ.get('RUNNER_TEMP') else Path.home() / '.cache').resolve()
    if sys.platform == 'darwin':
        if args.cache_dir is not None:
            raise RuntimeError('macOS voice uses its native cache; omit the Linux cache override')
        model = Path.home() / 'Library/Caches/Cortex/voice' / MODEL
    else:
        model = cache_root / 'cortex/voice' / MODEL
    model.parent.mkdir(parents=True, exist_ok=True)
    ready = model.is_file() and model.stat().st_size == MODEL_BYTES and digest(model) == DIGEST
    if not ready:
        if not args.download_model:
            raise RuntimeError('Pinned QA model unavailable; no automatic download was requested')
        temporary = model.with_suffix('.qa-' + str(os.getpid()) + '.part')
        deadline = time.monotonic() + 180
        try:
            request = urllib.request.Request('https://huggingface.co/ggerganov/whisper.cpp/resolve/' +
                                             REVISION + '/' + MODEL,
                                             headers={'User-Agent': 'CortexPortableVoiceQA/1.0'})
            size = 0
            with urllib.request.urlopen(request, timeout=45) as response, temporary.open('xb') as output:
                while block := response.read(1024 * 1024):
                    size += len(block)
                    if size > MODEL_BYTES or time.monotonic() > deadline:
                        raise RuntimeError('Pinned model download exceeded its bound')
                    output.write(block)
            if size != MODEL_BYTES or digest(temporary) != DIGEST:
                raise RuntimeError('Pinned model verification failed')
            temporary.replace(model)
        finally:
            temporary.unlink(missing_ok=True)
    with wave.open(str(args.fixture)) as source:
        if (source.getnchannels(), source.getsampwidth(), source.getframerate()) != (1, 2, 16000):
            raise RuntimeError('Expected synthetic mono16kHz signed16 fixture')
        raw = source.readframes(source.getnframes())
    values = struct.unpack('<' + str(len(raw) // 2) + 'h', raw)
    pcm = struct.pack('<' + str(len(values)) + 'f', *(value / 32768 for value in values))
    payload = b'CTXPCM01' + struct.pack('<Q', len(values)) + pcm
    env = dict(os.environ)
    if sys.platform != 'darwin':
        env['XDG_CACHE_HOME'] = str(cache_root)
    started = time.monotonic()
    result = subprocess.run([str(args.binary.resolve()), '__voice-worker', MODEL],
                            input=payload, capture_output=True, env=env, timeout=240)
    report = {'binary_sha256': digest(args.binary), 'fixture_sha256': digest(args.fixture),
              'model_sha256': DIGEST, 'sample_count': len(values),
              'elapsed_ms': round((time.monotonic() - started) * 1000),
              'exit_code': result.returncode, 'synthetic_audio_only': True,
              'model_download_opt_in': args.download_model}
    if result.returncode == 0:
        value = json.loads(result.stdout)
        report['worker_status'] = value.get('status')
        report['synthetic_transcript'] = value.get('text', '')
    else:
        report['worker_status'] = 'process_failed'
        report['diagnostic'] = result.stderr.decode(errors='replace')[-300:]
    args.report.write_text(json.dumps(report, indent=2) + '\n')
    if result.returncode != 0 or report['worker_status'] != 'done':
        raise RuntimeError('Packaged voice worker failed; inspect the bounded QA report')
    text = report['synthetic_transcript'].lower()
    if 'cortex' not in text or 'test' not in text:
        raise RuntimeError('Packaged worker did not transcribe the synthetic test phrase')
    print(json.dumps(report))


if __name__ == '__main__':
    main()
