// Runs through the module the playground ships, without a page: how the run
// adapter treats its host, and what the extensions do in Wasm.
import { expect, test } from '@playwright/test';
import { Probe, type Host } from '../pkg/dolang_wasm.js';
import type { StrandInfo } from '../src/protocol';
import { abortAfter, recordingHost, runSource } from './wasm';

test('echo prints key arguments, one host write per line', async () => {
  const { result, output } = await runSource('echo status: ready count: 3');
  expect(result.error).toBeUndefined();
  expect(output).toBe('status: ready count: 3\n');
  const host = recordingHost();
  await runSource('echo one\necho two', host);
  expect(host.chunks).toEqual(['one\n', 'two\n']);
  // A source that fails to compile is an error too
  expect((await runSource('let =')).result.error).toBeDefined();
});

test('echo awaits the host, keeping output in order', async () => {
  // The first write settles last
  const chunks: string[] = [];
  let delay = 20;
  const host: Host & { chunks: string[] } = {
    chunks,
    write(_stream, data) {
      const text = new TextDecoder().decode(data);
      const ms = delay;
      delay = 0;
      return new Promise(resolve => setTimeout(() => {
        chunks.push(text);
        resolve();
      }, ms));
    },
    geometry: () => undefined,
  };
  const { result, output } = await runSource('echo one\necho two', host);
  expect(result.error).toBeUndefined();
  expect(output).toBe('one\ntwo\n');
});

test("a host's rejection is a Do error, which catch catches", async () => {
  const host: Host & { chunks: string[] } = {
    chunks: [],
    write: () => Promise.reject(new Error('host refused')),
    geometry: () => undefined,
  };
  expect((await runSource('echo hi', host)).result.error?.message).toContain('host refused');
  const { result } = await runSource('try\n  echo hi\n  false\ncatch _\n  true', host);
  expect(result.result).toBe('true');
});

test('aborting a run aborts the host call it is waiting on', async () => {
  let aborted = false;
  const host: Host & { chunks: string[] } = {
    chunks: [],
    write(_stream, _data, signal) {
      signal.addEventListener('abort', () => aborted = true);
      return new Promise(() => {});
    },
    geometry: () => undefined,
  };
  const { result } = await runSource('echo hang', host, abortAfter(50));
  expect(result.canceled).toBe(true);
  expect(aborted).toBe(true);
});

test('aborting a run cancels a loop that never suspends', async () => {
  const host = recordingHost();
  const { result } = await runSource('try\n  loop\n    nil\nfinally\n  echo cleanup', host, abortAfter(50));
  expect(result.canceled).toBe(true);
  expect(host.chunks.join('')).toBe('cleanup\n');
});

test("the console's geometry is the host's, or none", async () => {
  const source = 'import term\nlet g = term.console.geometry()\n"$(g.rows)x$(g.cols)"';
  const host = recordingHost();
  expect((await runSource(source, host)).result.result).toBe('nilxnil');
  host.size = { rows: 30, cols: 72 };
  expect((await runSource(source, host)).result.result).toBe('30x72');
});

test('standard output and error write through the host, and standard input is unsupported', async () => {
  const host = recordingHost();
  const { result } = await runSource(String.raw`shell.stderr.write b"\xe2\x82"
echo one
shell.stdout.write "two\n"
shell.stderr.write b"\xac\n"
shell.stdin.read()`, host);
  expect(result.error?.message).toContain('no standard streams');
  expect(host.chunks).toEqual(['stderr: ', 'one\n', 'stdout: two\n', 'stderr: €\n']);
});

test('the term console styles output and is the output', async () => {
  const { result, output } = await runSource(`import term
let warning = term.text warning bold: true
echo $warning
print a b
term.console.write c b"d\\n"
[term.console.can_style, term.console.is_tty, term.console.geometry().cols, term.output() == term.console]`);
  expect(result.error).toBeUndefined();
  expect(result.result).toBe('[true, false, nil, true]');
  expect(output).toBe('\x1b[1mwarning\x1b[0m\nabcd\n');
});

test('an error carries its backtrace, in UTF-16 offsets', async () => {
  const source = 'def fail x\n  throw std.RuntimeError "bad $x"\necho "é😀" (fail 1)\n';
  const { error } = (await runSource(source)).result;
  expect(error?.message).toBe('bad 1');
  const frames = error?.frames.map(frame => {
    if (!frame.at || !('from' in frame.at)) throw new Error(`not in the source: ${JSON.stringify(frame)}`);
    return [frame.receiver, source.slice(frame.at.from, frame.at.to)];
  });
  expect(frames).toEqual([['fail', 'throw std.RuntimeError "bad $x"'], ['<main>', 'fail 1']]);
});

test('a probe snapshots the running strands, with frames in UTF-16 offsets', async () => {
  const source = 'import time\n# é😀\ndef nap => time.sleep 0.3\nlet bg = spawn do nap()\nfork\n  do nap()\nbg.join()\n';
  const probe = new Probe();
  // Before the run starts, there is nothing to see
  expect(await probe.snapshot()).toBeUndefined();
  const run = runSource(source, recordingHost(), new AbortController().signal, probe);
  await new Promise(resolve => setTimeout(resolve, 100));
  const strands: StrandInfo[] = await probe.snapshot();
  const here = (strand: StrandInfo) => strand.frames.flatMap(frame =>
    frame.at && 'from' in frame.at ? [`${frame.receiver}: ${source.slice(frame.at.from, frame.at.to)}`] : []);
  const main = strands.find(strand => strand.parent === undefined && here(strand).some(line => line.startsWith('<main>')));
  expect(main).toBeDefined();
  expect(here(main!).at(-1)).toMatch(/^<main>: fork/);
  const scoped = strands.filter(strand => strand.parent === main!.id);
  expect(scoped.map(here)).toEqual([[expect.stringMatching(/^nap: time.sleep/), expect.stringMatching(/nap\(\)/)]]);
  const background = strands.filter(strand => strand !== main && strand.parent === undefined);
  expect(background.map(here)).toEqual([[expect.stringMatching(/^nap: time.sleep/), expect.stringMatching(/nap\(\)/)]]);
  expect((await run).result.error).toBeUndefined();
  // Once the run has ended, there is nothing to see again
  expect(await probe.snapshot()).toBeUndefined();
});

test("http's client refuses the options the browser can't honor", async () => {
  for (const option of ['unix_socket', 'named_pipe', 'proxy', 'cookies', 'ca_cert', 'identity', 'password', 'invalid_certs']) {
    const { error } = (await runSource(`import http\nhttp.Client ${option}: nil`)).result;
    expect(error?.message, option).toContain(`unsupported operation: \`${option}\` in the browser`);
  }
});

test("the test module's assertions", async () => {
  const { result } = await runSource(`import test
test.assert_ne 1 2
test.assert_type $std.Int 1
test.assert_throws $std.RuntimeError str: "assertion failed: 1 == 2" do
  test.assert_eq 1 2
"ok"`);
  expect(result.error).toBeUndefined();
  expect(result.result).toBe('ok');
  const failed = await runSource('import test\ntest.assert_eq 1 2 oops');
  expect(failed.result.error?.message).toContain('assertion failed: 1 == 2: oops');
});

test('the time extension sleeps, times out and tells the date', async () => {
  const { result } = await runSource(`import time
def check ok message
  if (!ok)
    throw std.RuntimeError $message
let start = time.DateTime.now()
time.sleep 0.05
let elapsed = (time.DateTime.now() - start)
check (elapsed.nanos >= 40000000) "sleep returned after $elapsed"
check (time.timeout(1, do :done:) == :done:) "timeout did not return the block result"
let timed_out = try
  time.timeout 0.01 do
    time.sleep 10000
    false
catch std.TimedOutError: _
  true
check $timed_out "timeout did not interrupt sleep"
check (time.DateTime.from_unix(1).rfc() == "1970-01-01T00:00:01Z") "from_unix"
check (time.DateTime.now().unix_secs > 1700000000) "DateTime.now"
check (time.Date.today().year >= 2024) "Date.today"
check (time.Date.from_ymd(2024, 2, 29).rfc() == "2024-02-29") "Date.from_ymd"
"time passed"`);
  expect(result.error).toBeUndefined();
  expect(result.result).toBe('time passed');
});

test('json and yaml round-trip, and pipelines run', async () => {
  for (const module of ['json', 'yaml']) {
    const { result } = await runSource(`import ${module}\n${module}.decode (${module}.encode [1, 2, 3])`);
    expect(result.error, module).toBeUndefined();
    expect(result.result, module).toBe('[1, 2, 3]');
  }
  const { result } = await runSource(
    'import strand:\n  - from\n  - each\n  - collect\npipeline\n  do from [1, 2, 3]\n  do each do |x| (x * 2)\n  do collect()',
  );
  expect(result.error).toBeUndefined();
  expect(result.result).toBe('[2, 4, 6]');
});

test('crypto.ed25519 delegates to SubtleCrypto in Wasm', async () => {
  const { result } = await runSource(`import crypto.ed25519: {PrivateKey, PublicKey}
import test: {assert, assert_eq}
def from_hex s@Str -> Bin
  let buf = BinBuf()
  for i = (0..s.len).by 2
    buf.push (int (s[i..(i + 2)]) base: 16)
  buf.freeze()
let seed = from_hex "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60"
let expected_pk = from_hex "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
let expected_sig = from_hex "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
let sk = PrivateKey $seed
let pk = sk.public_key()
assert_eq $pk.export() $expected_pk
assert_eq (PublicKey(pk.export(format: :PEM:), format: :PEM:)) $pk
assert_eq (PrivateKey(sk.export(format: :OPENSSH:), format: :OPENSSH:)) $sk
assert_eq $sk.sign(b"") $expected_sig
assert (pk.verify "" expected_sig)
let gen = PrivateKey.generate()
let sig = gen.sign "msg"
assert (gen.public_key().verify "msg" sig)
assert (!(gen.public_key().verify "other" sig))
let small_pk = PublicKey (from_hex "0100000000000000000000000000000000000000000000000000000000000000")
let small_sig = from_hex "01000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
assert (!(small_pk.verify b"anything" small_sig))
"ed25519 passed"`);
  expect(result.error).toBeUndefined();
  expect(result.result).toBe('ed25519 passed');
});

test('crypto.hmac and crypto.hkdf delegate to SubtleCrypto in Wasm', async () => {
  const { result } = await runSource(`import crypto.hmac
import crypto.hkdf
import io
import test: {assert, assert_eq}
def from_hex s@Str -> Bin
  let buf = BinBuf()
  for i = (0..s.len).by 2
    buf.push (int (s[i..(i + 2)]) base: 16)
  buf.freeze()
let expected_mac = from_hex "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
assert_eq (crypto.hmac.sha256 "Jefe" "what do ya want for nothing?") $expected_mac
assert (crypto.hmac.verify_sha256 "Jefe" (io.Cursor b"what do ya want for nothing?") expected_mac)
assert_eq $(crypto.hmac.sha256 b"" b"").len 32
let ikm = BinBuf()
for _ = (0..22)
  ikm.push 0x0b
let ikm_bin = ikm.freeze()
let salt = from_hex "000102030405060708090a0b0c"
let info = from_hex "f0f1f2f3f4f5f6f7f8f9"
let expected_okm = from_hex "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
assert_eq (crypto.hkdf.sha256 ikm_bin salt: salt info: info len: 42) $expected_okm
let prk = crypto.hkdf.Sha256.extract $ikm_bin salt: $salt
assert_eq $prk.bin.len 32
assert_eq (prk.expand info: info len: 42) $expected_okm
assert_eq $(crypto.hkdf.sha256 b"" len: 16).len 16
"hmac+hkdf passed"`);
  expect(result.error).toBeUndefined();
  expect(result.result).toBe('hmac+hkdf passed');
});

test('crypto.aes_gcm delegates to SubtleCrypto in Wasm', async () => {
  const { result } = await runSource(`import crypto: {AuthError}
import crypto.aes_gcm
import test: {assert, assert_eq, assert_throws}
def from_hex s@Str -> Bin
  let buf = BinBuf()
  for i = (0..s.len).by 2
    buf.push (int (s[i..(i + 2)]) base: 16)
  buf.freeze()
let k128 = from_hex "00000000000000000000000000000000"
let n0 = from_hex "000000000000000000000000"
let tc1 = from_hex "00000000000000000000000058e2fccefa7e3061367f1d57a4e7455a"
assert_eq (crypto.aes_gcm.encrypt k128 b"" nonce: n0) $tc1
assert_eq (crypto.aes_gcm.decrypt k128 tc1) b""
let k256 = from_hex "feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308"
let n4 = from_hex "cafebabefacedbaddecaf888"
let aad = from_hex "feedfacedeadbeeffeedfacedeadbeefabaddad2"
let pt = from_hex "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39"
let tc16 = from_hex "cafebabefacedbaddecaf888522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f66276fc6ece0f4e1768cddf8853bb2d551b"
let key = crypto.aes_gcm.Key $k256
assert_eq (key.encrypt pt aad: aad nonce: n4) $tc16
assert_eq (key.decrypt tc16 aad: aad) $pt
assert_throws $AuthError do
  key.decrypt $tc16 aad: "wrong"
let gen = crypto.aes_gcm.Key.generate()
let s1 = gen.encrypt "hello"
let s2 = gen.encrypt "hello"
assert (s1 != s2)
assert_eq (gen.decrypt s1) b"hello"
"aes_gcm passed"`);
  expect(result.error).toBeUndefined();
  expect(result.result).toBe('aes_gcm passed');
});
