# Appended to netcfg.py, which defines GATEWAY and PORT. Installs one nftables
# output rule over raw netlink (the guest ships no nft): reject tcp to
# GATEWAY:PORT, for the core and its workers.
import socket
import struct

NETLINK_NETFILTER, NFTABLES = 12, 10
REQUEST, ACK, CREATE, APPEND = 1, 4, 0x400, 0x800
BATCH_BEGIN, BATCH_END = 16, 17
NEW_TABLE, NEW_CHAIN, NEW_RULE = (NFTABLES << 8 | kind for kind in (0, 3, 6))
TABLE_NAME = 1
CHAIN_TABLE, CHAIN_NAME, CHAIN_HOOK, CHAIN_TYPE = 1, 3, 4, 7
RULE_TABLE, RULE_CHAIN, RULE_EXPRESSIONS = 1, 2, 4
LIST_ELEMENT, EXPRESSION_NAME, EXPRESSION_DATA = 1, 1, 2
HOOK_NUMBER, HOOK_PRIORITY, LOCAL_OUT = 1, 2, 3
NETWORK_HEADER, TRANSPORT_HEADER = 1, 2
REGISTER, EQUAL, DATA_VALUE, TCP_RESET = 1, 0, 1, 1
TABLE, CHAIN = b'saturn\0', b'output\0'


def be32(value):
    return struct.pack('>I', value)


def attr(kind, data):
    padding = b'\0' * (-len(data) % 4)
    return struct.pack('=HH', 4 + len(data), kind) + data + padding


def message(kind, flags, data=b'', family=socket.AF_INET, resource=0):
    header = struct.pack('=IHHII', 20 + len(data), kind, REQUEST | flags, 0, 0)
    return header + struct.pack('=BBH', family, 0, socket.htons(resource)) + data


def expression(name, *values):
    data = b''.join(attr(i, value) for i, value in enumerate(values, 1))
    return attr(LIST_ELEMENT, attr(EXPRESSION_NAME, name) + attr(EXPRESSION_DATA, data))


def match(base, offset, value):
    load = expression(
        b'payload\0', be32(REGISTER), be32(base), be32(offset), be32(len(value))
    )
    return load + expression(b'cmp\0', be32(REGISTER), be32(EQUAL), attr(DATA_VALUE, value))


changes = [
    message(NEW_TABLE, ACK | CREATE, attr(TABLE_NAME, TABLE)),
    message(
        NEW_CHAIN, ACK | CREATE,
        attr(CHAIN_TABLE, TABLE)
        + attr(CHAIN_NAME, CHAIN)
        + attr(CHAIN_HOOK, attr(HOOK_NUMBER, be32(LOCAL_OUT)) + attr(HOOK_PRIORITY, be32(0)))
        + attr(CHAIN_TYPE, b'filter\0'),
    ),
    message(
        NEW_RULE, ACK | CREATE | APPEND,
        attr(RULE_TABLE, TABLE)
        + attr(RULE_CHAIN, CHAIN)
        + attr(
            RULE_EXPRESSIONS,
            match(NETWORK_HEADER, 9, bytes([socket.IPPROTO_TCP]))
            + match(NETWORK_HEADER, 16, socket.inet_aton(GATEWAY))
            + match(TRANSPORT_HEADER, 2, struct.pack('>H', PORT))
            + expression(b'reject\0', be32(TCP_RESET)),
        ),
    ),
]
try:
    with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, NETLINK_NETFILTER) as netfilter:
        netfilter.settimeout(5)
        netfilter.bind((0, 0))
        netfilter.send(
            message(BATCH_BEGIN, 0, family=0, resource=NFTABLES)
            + b''.join(changes)
            + message(BATCH_END, 0, family=0, resource=NFTABLES)
        )
        # The kernel refuses a change only in its reply, never from send().
        for _ in changes:
            code, = struct.unpack_from('=i', netfilter.recv(4096), 16)
            if code:
                raise OSError(-code, 'nftables refused the rule')
except OSError as error:
    # The init line drops stderr; stdout reaches the console log.
    print(f'saturn: gateway port rule not installed: {error}', flush=True)
    raise SystemExit(1)
