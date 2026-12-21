// 印刷の宛先の検証 (extension/lib/config.js の printerAddr) の単体テスト。host (host/src/print.rs の printer_addr) と同じ規則:
//
//   node --test test/print-pdf.test.mjs      (npm install は要らない)
//
// 拡張の口 ({type:'print_pdf'}・{type:'printer_info'} (0.5.27〜)) を通した振る舞いは test/legacy-alc.test.mjs (chrome の偽物がそこにある)。

import assert from 'node:assert/strict';
import { test } from 'node:test';

import { printerAddr } from '../extension/lib/config.js';

test('LAN の IPv4 は port 631 を付けた形で受ける', () => {
  for (const [s, want] of [
    ['192.168.1.20', '192.168.1.20:631'],
    ['192.168.1.20:631', '192.168.1.20:631'],
    ['10.0.0.1', '10.0.0.1:631'],
    ['172.16.0.1:631', '172.16.0.1:631'],
    ['172.31.255.254', '172.31.255.254:631'],
    ['192.168.0.0', '192.168.0.0:631'],
  ]) {
    assert.equal(printerAddr(s), want, s);
  }
});

test('ホスト名・LAN の外・631 以外の port・崩れた形は受けない', () => {
  for (const s of [
    undefined,
    null,
    5,
    {},
    '',
    'printer.local',
    'printer.local:631',
    '192.0.2.10',
    '8.8.8.8:631',
    '172.32.0.1',
    '172.15.255.255',
    '127.0.0.1',
    '169.254.1.1',
    '192.168.1.20:9100',
    '192.168.1.20:',
    '192.168.1.20:0631',
    '192.168.1.20:631:631',
    '192.168.1',
    '192.168.1.256',
    '192.168.01.20',
    ' 192.168.1.20',
    '192.168.1.20\n',
    '[::1]:631',
    'fd00::1',
    'http://192.168.1.20:631',
  ]) {
    assert.equal(printerAddr(s), null, String(s));
  }
});
