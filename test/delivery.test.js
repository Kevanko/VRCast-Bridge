import test from 'node:test';
import assert from 'node:assert/strict';
import { chooseDelivery, describeDelivery, isAutoDelivery, questLink } from '../src/delivery.js';

test('жив свой сервер — выбирается он, предпочтительно активный', () => {
  const d = chooseDelivery({ servers: [{ id: 'a', reachable: true }, { id: 'b', reachable: true }], activeServerId: 'b', tunnelAvailable: true });
  assert.equal(d.mode, 'remote'); assert.equal(d.serverId, 'b'); assert.equal(d.friendsCanSee, true);
});

test('сервер мёртв — туннель; friendsCanSee только когда туннель реально отдаёт', () => {
  const dead = [{ id: 'a', reachable: false }];
  const wait = chooseDelivery({ servers: dead, tunnelAvailable: true, tunnelServes: null, tunnelState: 'starting' });
  assert.equal(wait.mode, 'tunnel'); assert.equal(wait.friendsCanSee, false); assert.match(wait.reason, /Свой сервер не отвечает/);
  const ok = chooseDelivery({ servers: dead, tunnelAvailable: true, tunnelServes: true });
  assert.equal(ok.friendsCanSee, true);
  const failed = chooseDelivery({ tunnelAvailable: true, tunnelServes: false, tunnelState: 'error' });
  assert.equal(failed.mode, 'tunnel'); assert.equal(failed.friendsCanSee, false); assert.match(failed.reason, /пробую другие/);
});

test('ни сервера, ни туннеля — только локально, с причиной', () => {
  const d = chooseDelivery({ servers: [], tunnelAvailable: false });
  assert.equal(d.mode, 'local'); assert.equal(d.friendsCanSee, false); assert.ok(d.reason.length > 10);
});

test('сервер ещё не проверен — решение откладывается, режим не прыгает', () => {
  const d = chooseDelivery({ servers: [{ id: 'a', reachable: null }], tunnelAvailable: true });
  assert.equal(d.pending, true); assert.equal(d.mode, null);
});

test('авто по умолчанию; сохранённые явные настройки остаются ручными', () => {
  assert.equal(isAutoDelivery({}), true);
  assert.equal(isAutoDelivery({ outputMode: 'local' }), true);
  assert.equal(isAutoDelivery({ outputMode: 'tunnel' }), false);
  assert.equal(isAutoDelivery({ outputMode: 'remote' }), false);
  assert.equal(isAutoDelivery({ outputMode: 'tunnel', deliveryAuto: true }), true);
  assert.equal(isAutoDelivery({ outputMode: 'local', deliveryAuto: false }), false);
});

test('ссылка для Quest: только HTTPS HLS через туннель', () => {
  const q = questLink({ mode: 'tunnel', tunnelUrl: 'https://x.trycloudflare.com', tunnelServes: true });
  assert.equal(q.available, true); assert.equal(q.url, 'https://x.trycloudflare.com/stream/live.m3u8'); assert.equal(q.verified, true);
  assert.equal(questLink({ mode: 'tunnel', tunnelUrl: 'http://plain' }).available, false);
  const remote = questLink({ mode: 'remote' });
  assert.equal(remote.available, false); assert.match(remote.reason, /Quest/);
  assert.match(questLink({ mode: 'local' }).reason, /только я/);
});

test('describeDelivery: friendsCanSee по фактическому режиму', () => {
  const local = describeDelivery({ config: { outputMode: 'local', deliveryAuto: false } });
  assert.equal(local.friendsCanSee, false); assert.equal(local.auto, false); assert.match(local.friendsReason, /только я/);
  const tun = describeDelivery({ config: { outputMode: 'tunnel' }, tunnelUrl: 'https://a.b', tunnelServes: true });
  assert.equal(tun.friendsCanSee, true); assert.equal(tun.quest.available, true);
  const rem = describeDelivery({ config: { outputMode: 'remote' }, remoteLive: true });
  assert.equal(rem.friendsCanSee, true);
  const auto = describeDelivery({ config: { outputMode: 'local' }, decision: chooseDelivery({ tunnelAvailable: false }) });
  assert.equal(auto.auto, true); assert.match(auto.friendsReason, /нечем/);
});
