import importlib.util
from pathlib import Path
import tempfile
import unittest

source = Path(__file__).resolve().parents[1] / 'portable-voice-build.py'
spec = importlib.util.spec_from_file_location('portable_voice', source)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class PortableVoice(unittest.TestCase):
    def test_every_native_target_excludes_builder_isa(self):
        for target in module.TARGETS:
            values = module.environment(target)
            self.assertEqual(values['GGML_NATIVE'], 'OFF')
            for key in ('GGML_AMX_TILE', 'GGML_AMX_INT8', 'GGML_AMX_BF16', 'GGML_AVX512', 'GGML_AVX2'):
                self.assertEqual(values[key], 'OFF')
            if target.startswith('aarch64'):
                self.assertEqual(values['GGML_CPU_ARM_ARCH'], 'armv8-a')

    def test_actual_build_cache_and_flags_must_match_not_just_requested_env(self):
        target = 'x86_64-unknown-linux-gnu'
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            build = root / 'whisper-rs-sys-fixture/out/build'
            build.mkdir(parents=True)
            cache = build / 'CMakeCache.txt'
            values = module.environment(target)
            cache.write_text('\n'.join(k + ':BOOL=' + v for k, v in values.items()))
            flags = build / 'ggml/src/ggml-cpu/CMakeFiles/ggml-cpu.dir/flags.make'
            flags.parent.mkdir(parents=True)
            flags.write_text('CXX_FLAGS = -O3 -fPIC -std=gnu++17')
            self.assertTrue(module.check_build(root, target)[0]['portable_cpu_flags_verified'])
            flags.write_text('CXX_FLAGS = -O3 -march=native')
            with self.assertRaises(ValueError):
                module.check_build(root, target)
            flags.write_text('CXX_FLAGS = -O3 -fPIC')
            cache.write_text(cache.read_text().replace('GGML_AMX_INT8:BOOL=OFF', 'GGML_AMX_INT8:BOOL=ON'))
            with self.assertRaises(ValueError):
                module.check_build(root, target)


if __name__ == '__main__':
    unittest.main()
