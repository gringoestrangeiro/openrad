"""Chat wire format and engine flow, with synthetic identities only.

Record layouts mirror replies observed from the coordination service; all
names, IDs and texts here are synthetic.
"""
import tempfile
import unittest
from unittest.mock import patch

import radproto as p
from radvpn import Engine, Profile

OWN, PEER, STRANGER = 20, 10, 30
NID = 'ab' * 16
NET_CHAT, PRIVATE_CHAT = 650869716771930128, 650869882123976720
MSG = 650869887119392784


def node(rid, name, server='192.0.2.1'):
    return p.tlv(0x1317, p.u64(0x020001e1, rid) + p.u32(0x01000305, 0x1a000000 + rid)
                 + p.text16(0x03000304, name) + p.tlv(0x030001c9, server.encode('utf-16-be') + b'\0\1')
                 + p.u32(0x010003a0, 1))


def message(message_id=MSG, chat=PRIVATE_CHAT, author=PEER, text='olá ✓', kind=0, flags=2, extra=b''):
    body = (p.u64(0x02000381, chat) + p.u32(0x01000382, kind) + p.u64(0x02000383, message_id)
            + p.u64(0x020001e1, author) + p.u32(0x01000387, flags))
    if text is not None:
        body += p.tlv(0x0e000386, text.encode() + b'\0')
    return p.tlv(0x1346, body + extra)


def events(*records):
    return p.u32(p.SERVER_OPERATION, 48) + p.tlv(0x134c, p.u32(0x010003a6, 1) + b''.join(records))


def reply(request, kind, body=b'', error=0):
    return p.u32(p.SERVER_OPERATION, 47) + p.tlv(0x1349, p.u64(0x02000340, request)
        + p.u32(0x0100034a, request) + p.u32(0x010001d2, error)
        + p.tlv(0x1351, p.u32(0x01000380, kind) + body))


def snapshot():
    network = p.tlv(0x1315, p.tlv(0x0d000309, bytes.fromhex(NID)) + p.u32(0x0100030a, 2)
                    + p.text16(0x03000306, 'fixture') + p.u64(0x02000381, NET_CHAT)
                    + p.u64(0x02000383, MSG - 1))
    private = p.tlv(0x1347, p.u64(0x02000381, PRIVATE_CHAT) + p.u64(0x02000383, MSG - 2)
                    + node(PEER, 'peer', server=''))
    return p.u32(p.SERVER_OPERATION, 38) + p.tlv(0x1316, network + node(PEER, 'peer') + private)


class Control:
    def __init__(self):
        self.sent = []

    def send(self, data):
        self.sent.append(p.parse_records(data))

    def command(self, index=-1):
        records = self.sent[index]
        outer = p.parse_records(p.unique(records, 0x1348).value)
        return (p.read_u64(p.unique(outer, 0x02000340)),
                p.parse_records(p.unique(outer, 0x1352).value))


class WireTests(unittest.TestCase):
    def test_send_command_layout_and_utf8_terminator(self):
        data = p.build_chat_command(7, 7, p.CHAT_TYPES['send'], chat_id=PRIVATE_CHAT, local_id=3, text='olá')
        records = p.parse_records(data)
        self.assertEqual(p.unique(records, p.CLIENT_OPERATION).u32(), 48)
        outer = p.parse_records(p.unique(records, 0x1348).value)
        self.assertEqual(p.unique(outer, 0x0100034a).u32(), 7)
        body = p.parse_records(p.unique(outer, 0x1352).value)
        self.assertEqual([r.tag for r in body], [0x01000380, 0x02000381, 0x01000384, 0x0e000386])
        self.assertEqual(p.unique(body, 0x0e000386).value, 'olá'.encode() + b'\0')

    def test_history_command_uses_direction_and_four_byte_bool(self):
        body = p.parse_records(p.parse_records(p.unique(p.parse_records(p.build_chat_command(
            1, 1, 9, chat_id=NET_CHAT, message_ids=(MSG,), direction=0, inclusive=True)), 0x1348).value)[2].value)
        self.assertEqual(p.unique(body, 0x01000397).u32(), 0)
        self.assertEqual(p.unique(body, 0x0b00039e).value, b'\0\0\0\1')

    def test_invalid_commands_are_rejected(self):
        for kwargs in (dict(text=''), dict(text='a\0b'), dict(text='x' * (p.CHAT_TEXT_LIMIT + 1))):
            with self.assertRaises(ValueError):
                p.build_chat_command(1, 1, 2, chat_id=1, local_id=1, **kwargs)
        with self.assertRaises(ValueError):
            p.build_chat_command(1, 1, 12)
        with self.assertRaises(ValueError):
            p.build_chat_get_nodes(1, range(1, 52))

    def test_snowflake_and_filetime_clocks(self):
        self.assertEqual(p.chat_time_ms(5 << 22), p.CHAT_EPOCH_MS + 5)
        filetime = (p.CHAT_EPOCH_MS + 11644473600000) * 10000
        self.assertEqual(p.filetime_ms(p.Record(0x04000389, filetime.to_bytes(8, 'big'))), p.CHAT_EPOCH_MS)

    def test_events_cover_all_five_lists(self):
        parsed = p.chat_events(events(
            message(),
            p.tlv(0x1347, p.u64(0x02000381, PRIVATE_CHAT) + p.u64(0x02000383, MSG) + node(PEER, 'peer', '')),
            p.tlv(0x134a, p.u64(0x02000381, PRIVATE_CHAT) + p.u64(0x02000383, MSG) + p.u32(0x01000385, 3)),
            p.tlv(0x134b, p.u64(0x02000381, PRIVATE_CHAT) + p.u64(0x020001e1, PEER)),
            p.tlv(0x1357, p.u64(0x02000381, PRIVATE_CHAT))))
        self.assertEqual([e['event'] for e in parsed], ['message', 'private_chat', 'status', 'typing', 'chat_left'])
        self.assertEqual(parsed[0]['text'], 'olá ✓')
        self.assertEqual(parsed[1]['peer']['server'], None)  # Empty UTF-16 text (only U+0001).
        self.assertEqual(parsed[2]['status'], 'read')

    def test_system_edit_and_delete_messages(self):
        stamp = p.tlv(0x04000389, ((p.CHAT_EPOCH_MS + 11644473600000) * 10000).to_bytes(8, 'big'))
        created = p.chat_events(events(message(kind=1, text=None, extra=p.u64(0x020001e1, OWN))))[0]
        self.assertEqual((created['kind'], created['subject']), ('private_chat_created', OWN))
        edited = p.chat_events(events(message(text='new', flags=0, extra=stamp)))[0]
        self.assertTrue(edited['edited'] and not edited['deleted'])
        deleted = p.chat_events(events(message(text=None, flags=1, extra=stamp)))[0]
        self.assertTrue(deleted['deleted'] and not deleted['edited'] and deleted['text'] is None)

    def test_reply_parsing_and_errors(self):
        parsed = p.chat_reply(reply(4, 2, p.u64(0x02000383, MSG)))
        self.assertEqual((parsed['request_id'], parsed['type'], parsed['message_ids']), (4, 2, [MSG]))
        self.assertEqual(p.chat_reply(reply(5, 2, error=30))['error'], 30)

    def test_chat_state_snapshot_dedup_edit_and_prune(self):
        state = p.ChatState(OWN)
        state.snapshot(snapshot())
        self.assertEqual(state.find(network='fixture')['chat_id'], NET_CHAT)
        self.assertEqual(state.find(network=NID.upper())['chat_id'], NET_CHAT)
        self.assertEqual(state.find(rid=PEER)['chat_id'], PRIVATE_CHAT)
        first = p.chat_events(events(message()))[0]
        self.assertTrue(state.apply(dict(first)))
        self.assertFalse(state.apply(dict(first)))  # Live/history overlap.
        changed = dict(first, text='edited', changed_ms=1)
        self.assertTrue(state.apply(changed))
        self.assertEqual(state.chats[PRIVATE_CHAT]['last_message_id'], MSG)
        state.apply(dict(event='chat_left', chat_id=PRIVATE_CHAT))
        self.assertIsNone(state.find(rid=PEER))
        state.prune({})
        self.assertIsNone(state.find(network='fixture'))


class EngineChatTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        identity = p.Identity(OWN, '26.0.0.1', 'own', b'a' * 16, b'fixture-password', '127.0.0.1')
        self.engine = Engine(identity, Profile(directory.name), passive=True)
        self.control = Control()
        self.results = []

    def start(self, **body):
        self.engine._chat_start(self.control, body, self.results.append)

    def test_first_private_message_opens_the_chat_then_sends(self):
        self.start(op='chat_send', rid=PEER, text='hello')
        request, body = self.control.command()
        self.assertEqual(p.unique(body, 0x01000380).u32(), 0)
        self.engine._chat_control(self.control, reply(request, 0, p.u64(0x02000381, PRIVATE_CHAT) + node(PEER, 'peer', '')))
        request, body = self.control.command()
        self.assertEqual((p.unique(body, 0x01000380).u32(), p.read_u64(p.unique(body, 0x02000381))), (2, PRIVATE_CHAT))
        self.assertFalse(self.results)
        self.engine._chat_control(self.control, reply(request, 2, p.u64(0x02000383, MSG)))
        self.assertEqual(self.results[0]['message_id'], MSG)
        self.assertEqual(self.engine.chat.find(rid=PEER)['name'], 'peer')

    def test_flood_limit_is_paced_and_retried(self):
        self.engine.chat.snapshot(snapshot())
        clock = [100.0]
        with patch('radvpn.time.monotonic', lambda: clock[0]):
            self.start(op='chat_send', network='fixture', text='one')
            self.start(op='chat_send', network='fixture', text='two')
            self.assertEqual(len(self.control.sent), 1)  # Second send waits for spacing.
            request, _ = self.control.command()
            self.engine._chat_control(self.control, reply(request, 2, error=30))
            clock[0] += self.engine.CHAT_SPACING
            self.engine._chat_flush(self.control)
            request, body = self.control.command()
            self.assertEqual(p.decode_utf8z(p.unique(body, 0x0e000386)), 'one')  # Retried first.
            self.engine._chat_control(self.control, reply(request, 2, p.u64(0x02000383, MSG)))
            clock[0] += self.engine.CHAT_SPACING
            self.engine._chat_flush(self.control)
            _, body = self.control.command()
            self.assertEqual(p.decode_utf8z(p.unique(body, 0x0e000386)), 'two')
        self.assertEqual(self.results, [dict(ok=True, chat_id=NET_CHAT, type='network', message_id=MSG,
                                             time_ms=p.chat_time_ms(MSG))])

    def test_status_and_typing_complete_without_a_server_reply(self):
        self.engine.chat.snapshot(snapshot())
        self.start(op='chat_typing', rid=PEER)
        self.start(op='chat_read', rid=PEER)
        self.assertEqual([r['ok'] for r in self.results], [True, True])
        _, body = self.control.command()
        self.assertEqual((p.unique(body, 0x01000380).u32(), p.unique(body, 0x01000385).u32()), (10, 3))
        self.assertFalse(self.engine.chat_pending)

    def test_history_resolves_unknown_author_names_with_op_49(self):
        self.engine.chat.snapshot(snapshot())
        self.start(op='chat_history', network='fixture', count=10)
        request, body = self.control.command()
        self.assertTrue(p.unique(body, 0x0b00039e).u32())  # Inclusive of the known latest message.
        self.engine._chat_control(self.control, reply(request, 9,
            message(chat=NET_CHAT, author=STRANGER, flags=0)))
        lookup = p.parse_records(p.unique(self.control.sent[-1], 0x1358).value)
        self.assertEqual(p.read_u64(p.unique(lookup, 0x020001e1)), STRANGER)
        nodes = p.u32(p.SERVER_OPERATION, 49) + p.tlv(0x1359, p.u64(0x02000340, p.read_u64(
            p.unique(lookup, 0x02000340))) + p.u64(0x0200030f, 0) + node(STRANGER, 'stranger'))
        self.engine._chat_control(self.control, nodes)
        self.assertEqual(self.results[0]['messages'][0]['author_name'], 'stranger')

    def test_incoming_private_message_is_published_and_acknowledged_once(self):
        self.engine.chat.snapshot(snapshot())
        published = []
        self.engine.add_chat_listener(published.append)
        for _ in range(2):
            self.engine._chat_control(self.control, events(message()))
        self.assertEqual(len(published), 1)
        self.assertEqual((published[0]['author_name'], published[0]['own']), ('peer', False))
        _, body = self.control.command()
        self.assertEqual((p.unique(body, 0x01000380).u32(), p.unique(body, 0x01000385).u32()), (10, 2))
        self.assertEqual(len(self.control.sent), 1)

    def test_unknown_targets_fail_without_network_traffic(self):
        for body in (dict(op='chat_send', network='missing', text='x'), dict(op='chat_read', rid=PEER),
                     dict(op='chat_send', chat_id=1, text='x')):
            with self.assertRaises(ValueError):
                self.start(**body)
        self.assertFalse(self.control.sent)


if __name__ == '__main__':
    unittest.main()
