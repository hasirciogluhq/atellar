//! Building blocks of a transaction on the Atellar table: chains, sets, maps
//! and rules.

use std::net::IpAddr;

use nix::libc::{self, c_int};

use crate::netlink::{Attrs, Batch};

const TABLE: &str = "atellar";

// Attribute types of linux/netfilter/nf_tables.h that libc does not have.
const NFTA_LIST_ELEM: u16 = 1;
const NFTA_TABLE_NAME: u16 = 1;
const NFTA_HOOK_HOOKNUM: u16 = 1;
const NFTA_HOOK_PRIORITY: u16 = 2;
const NFTA_CHAIN_TABLE: u16 = 1;
const NFTA_CHAIN_NAME: u16 = 3;
const NFTA_CHAIN_HOOK: u16 = 4;
const NFTA_CHAIN_TYPE: u16 = 7;
const NFTA_RULE_TABLE: u16 = 1;
const NFTA_RULE_CHAIN: u16 = 2;
const NFTA_RULE_EXPRESSIONS: u16 = 4;
const NFTA_SET_TABLE: u16 = 1;
const NFTA_SET_NAME: u16 = 2;
const NFTA_SET_FLAGS: u16 = 3;
const NFTA_SET_KEY_TYPE: u16 = 4;
const NFTA_SET_KEY_LEN: u16 = 5;
const NFTA_SET_DATA_TYPE: u16 = 6;
const NFTA_SET_DATA_LEN: u16 = 7;
const NFTA_SET_DESC: u16 = 9;
const NFTA_SET_ID: u16 = 10;
const NFTA_SET_USERDATA: u16 = 13;
const NFTA_SET_DESC_SIZE: u16 = 1;
const NFTA_SET_DESC_CONCAT: u16 = 2;
const NFTA_SET_FIELD_LEN: u16 = 1;
const NFTA_SET_ELEM_LIST_TABLE: u16 = 1;
const NFTA_SET_ELEM_LIST_SET: u16 = 2;
const NFTA_SET_ELEM_LIST_ELEMENTS: u16 = 3;
const NFTA_SET_ELEM_LIST_SET_ID: u16 = 4;
const NFTA_SET_ELEM_KEY: u16 = 1;
const NFTA_SET_ELEM_DATA: u16 = 2;
const NFTA_SET_ELEM_KEY_END: u16 = 10;
const NFTA_DATA_VALUE: u16 = 1;
const NFTA_DATA_VERDICT: u16 = 2;
const NFTA_VERDICT_CODE: u16 = 1;
const NFTA_VERDICT_CHAIN: u16 = 2;
const NFTA_EXPR_NAME: u16 = 1;
const NFTA_EXPR_DATA: u16 = 2;
const NFTA_META_DREG: u16 = 1;
const NFTA_META_KEY: u16 = 2;
const NFTA_META_SREG: u16 = 3;
const NFTA_CMP_SREG: u16 = 1;
const NFTA_CMP_OP: u16 = 2;
const NFTA_CMP_DATA: u16 = 3;
const NFTA_BITWISE_SREG: u16 = 1;
const NFTA_BITWISE_DREG: u16 = 2;
const NFTA_BITWISE_LEN: u16 = 3;
const NFTA_BITWISE_MASK: u16 = 4;
const NFTA_BITWISE_XOR: u16 = 5;
const NFTA_IMMEDIATE_DREG: u16 = 1;
const NFTA_IMMEDIATE_DATA: u16 = 2;
const NFTA_LOOKUP_SET: u16 = 1;
const NFTA_LOOKUP_SREG: u16 = 2;
const NFTA_LOOKUP_DREG: u16 = 3;
const NFTA_LOOKUP_SET_ID: u16 = 4;
const NFTA_LOOKUP_FLAGS: u16 = 5;
const NFTA_PAYLOAD_DREG: u16 = 1;
const NFTA_PAYLOAD_BASE: u16 = 2;
const NFTA_PAYLOAD_OFFSET: u16 = 3;
const NFTA_PAYLOAD_LEN: u16 = 4;
const NFTA_CT_DREG: u16 = 1;
const NFTA_CT_KEY: u16 = 2;
const NFTA_CT_DIRECTION: u16 = 3;
const NFTA_CT_SREG: u16 = 4;
const NFTA_NAT_TYPE: u16 = 1;
const NFTA_NAT_FAMILY: u16 = 2;
const NFTA_NAT_REG_ADDR_MIN: u16 = 3;
const NFTA_NAT_REG_PROTO_MIN: u16 = 5;
const NFTA_FIB_DREG: u16 = 1;
const NFTA_FIB_RESULT: u16 = 2;
const NFTA_FIB_FLAGS: u16 = 3;
const NFTA_FIB_F_DADDR: c_int = 1 << 1;
const NFTA_FIB_F_MARK: c_int = 1 << 2;
const NFT_FIB_RESULT_OIFNAME: c_int = 2;
const NFTA_NG_DREG: u16 = 1;
const NFTA_NG_MODULUS: u16 = 2;
const NFTA_NG_TYPE: u16 = 3;
const NFT_SET_CONCAT: c_int = 0x80;
pub const IP_CT_DIR_ORIGINAL: u8 = 0;

/// The VRF slave a packet arrived on (kernel 5.5), while NFT_META_IIFNAME is
/// the VRF itself.
pub const NFT_META_SDIFNAME: c_int = 34;

/// Flags of a set of concatenated ranges.
pub const INTERVAL: c_int = libc::NFT_SET_INTERVAL;
/// Flags of a set that lives and dies with the rule using it.
pub const ANONYMOUS: c_int = libc::NFT_SET_ANONYMOUS | libc::NFT_SET_CONSTANT;

/// Elements per message: an element takes at most about 100 bytes, and the
/// list attribute holding them at most 64 KiB.
const ELEMENTS_PER_MESSAGE: usize = 512;

/// The 32-bit register `i` (0 to 15).
pub const fn reg(i: usize) -> c_int {
    libc::NFT_REG32_00 + i as c_int
}

/// A data type of nft, which the kernel only stores for the listing.
#[derive(Clone, Copy)]
pub struct Type {
    id: c_int,
    len: usize,
    host_order: bool,
}

pub const VERDICT: Type = Type { id: libc::NFT_DATA_VERDICT as c_int, len: 0, host_order: false };
pub const INTEGER: Type = Type { id: 4, len: 4, host_order: true };
pub const ADDR4: Type = Type { id: 7, len: 4, host_order: false };
pub const ADDR6: Type = Type { id: 8, len: 16, host_order: false };
pub const PROTO: Type = Type { id: 12, len: 1, host_order: false };
pub const PORT: Type = Type { id: 13, len: 2, host_order: false };
pub const MARK: Type = Type { id: 19, len: 4, host_order: true };
pub const IFNAME: Type = Type { id: 41, len: 16, host_order: true };

/// The type of concatenated fields: 6 bits per field and lengths padded to
/// registers.
fn concat(types: &[Type]) -> (c_int, c_int) {
    match types {
        [t] => (t.id, t.len as c_int),
        _ => types.iter().fold((0, 0), |(id, len), t| (id << 6 | t.id, len + t.len.next_multiple_of(4) as c_int)),
    }
}

/// A packet field that a set key can hold.
#[derive(Clone, Copy, PartialEq)]
pub enum Field {
    /// meta mark & 0xffff
    Zone,
    /// ct mark
    CtMark,
    Src,
    Dst,
    /// meta l4proto
    Proto,
    /// th dport
    Port,
}

impl Field {
    fn data_type(self, v6: bool) -> Type {
        match self {
            Self::Zone | Self::CtMark => MARK,
            Self::Src | Self::Dst if v6 => ADDR6,
            Self::Src | Self::Dst => ADDR4,
            Self::Proto => PROTO,
            Self::Port => PORT,
        }
    }
}

/// The set key matching [`Rule::load`] of the same fields.
pub fn key_type(v6: bool, fields: &[Field]) -> Vec<Type> {
    fields.iter().map(|f| f.data_type(v6)).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Accept,
    Drop,
    Return,
    Jump(String),
    Goto(String),
}

impl Verdict {
    fn encode(&self, a: &mut Attrs) {
        let (code, chain) = match self {
            Self::Accept => (libc::NF_ACCEPT, None),
            Self::Drop => (libc::NF_DROP, None),
            Self::Return => (libc::NFT_RETURN, None),
            Self::Jump(chain) => (libc::NFT_JUMP, Some(chain)),
            Self::Goto(chain) => (libc::NFT_GOTO, Some(chain)),
        };
        a.nest(NFTA_DATA_VERDICT, |a| {
            a.int(NFTA_VERDICT_CODE, code);
            if let Some(chain) = chain {
                a.str(NFTA_VERDICT_CHAIN, chain);
            }
        });
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    None,
    Data(Vec<u8>),
    Verdict(Verdict),
}

/// A set or map element. `end` makes it the inclusive range `key` to `end` of
/// an interval set.
#[derive(Clone, Debug, PartialEq)]
pub struct Element {
    pub key: Vec<u8>,
    pub end: Option<Vec<u8>>,
    pub value: Value,
}

impl From<Vec<u8>> for Element {
    fn from(key: Vec<u8>) -> Self {
        Self { key, end: None, value: Value::None }
    }
}

impl Element {
    fn encode(&self, a: &mut Attrs) {
        a.nest(NFTA_SET_ELEM_KEY, |a| {
            a.bytes(NFTA_DATA_VALUE, &self.key);
        });
        if let Some(end) = &self.end {
            a.nest(NFTA_SET_ELEM_KEY_END, |a| {
                a.bytes(NFTA_DATA_VALUE, end);
            });
        }
        match &self.value {
            Value::None => {}
            Value::Data(data) => {
                a.nest(NFTA_SET_ELEM_DATA, |a| {
                    a.bytes(NFTA_DATA_VALUE, data);
                });
            }
            Value::Verdict(verdict) => {
                a.nest(NFTA_SET_ELEM_DATA, |a| verdict.encode(a));
            }
        }
    }
}

/// A set or map of the transaction, for lookups.
pub struct Set {
    name: String,
    id: c_int,
}

/// A transaction that rebuilds the table.
pub struct Table {
    batch: Batch,
    sets: c_int,
    rules: usize,
}

impl Table {
    /// Starts from an empty table. Adding it first makes the delete succeed
    /// when there is none.
    pub fn reset() -> Self {
        let mut t = Self { batch: Batch::new(), sets: 0, rules: 0 };
        t.message(libc::NFT_MSG_NEWTABLE);
        t.message(libc::NFT_MSG_DELTABLE);
        t.message(libc::NFT_MSG_NEWTABLE);
        t
    }

    pub fn delete(mut self) -> Batch {
        self.message(libc::NFT_MSG_DELTABLE);
        self.finish()
    }

    pub fn finish(self) -> Batch {
        self.batch
    }

    fn message(&mut self, kind: c_int) {
        let flags = if kind == libc::NFT_MSG_NEWTABLE { libc::NLM_F_CREATE } else { 0 };
        self.batch.push(kind, flags, format!("table {TABLE}"), |a| {
            a.str(NFTA_TABLE_NAME, TABLE);
        });
    }

    /// Adds a chain reached by jumps.
    pub fn chain(&mut self, name: &str) {
        self.add_chain(name, |_| {});
    }

    /// Adds a chain of `kind` ("filter" or "nat") on a netfilter hook.
    pub fn base_chain(&mut self, name: &str, kind: &str, hook: c_int, priority: c_int) {
        self.add_chain(name, |a| {
            a.nest(NFTA_CHAIN_HOOK, |a| {
                a.int(NFTA_HOOK_HOOKNUM, hook).int(NFTA_HOOK_PRIORITY, priority);
            })
            .str(NFTA_CHAIN_TYPE, kind);
        });
    }

    fn add_chain(&mut self, name: &str, hook: impl FnOnce(&mut Attrs)) {
        self.batch.push(libc::NFT_MSG_NEWCHAIN, libc::NLM_F_CREATE, format!("chain {name}"), |a| {
            hook(a.str(NFTA_CHAIN_TABLE, TABLE).str(NFTA_CHAIN_NAME, name));
        });
    }

    /// Appends a rule to a chain.
    pub fn rule(&mut self, chain: &str, rule: Rule) {
        self.rules += 1;
        let subject = format!("rule {} in chain {chain}", self.rules);
        self.batch.push(libc::NFT_MSG_NEWRULE, libc::NLM_F_CREATE | libc::NLM_F_APPEND, subject, |a| {
            a.str(NFTA_RULE_TABLE, TABLE).str(NFTA_RULE_CHAIN, chain).nest(NFTA_RULE_EXPRESSIONS, |a| {
                a.append(&rule.0);
            });
        });
    }

    /// Adds a set, or a map when `value` is not empty. A key of several types
    /// is a concatenation. Anonymous sets take a name with %d.
    pub fn set(&mut self, name: &str, key: &[Type], value: &[Type], flags: c_int, elements: &[Element]) -> Set {
        self.sets += 1;
        let set = Set { name: name.into(), id: self.sets };
        let mut flags = flags;
        if !value.is_empty() {
            flags |= libc::NFT_SET_MAP;
        }
        if key.len() > 1 {
            flags |= NFT_SET_CONCAT;
        }
        self.batch.push(libc::NFT_MSG_NEWSET, libc::NLM_F_CREATE, format!("set {name}"), |a| {
            let (id, len) = concat(key);
            a.str(NFTA_SET_TABLE, TABLE).str(NFTA_SET_NAME, name).int(NFTA_SET_ID, set.id).int(NFTA_SET_FLAGS, flags);
            a.int(NFTA_SET_KEY_TYPE, id).int(NFTA_SET_KEY_LEN, len);
            if !value.is_empty() {
                let (id, len) = concat(value);
                a.int(NFTA_SET_DATA_TYPE, id).int(NFTA_SET_DATA_LEN, len);
            }
            a.nest(NFTA_SET_DESC, |a| {
                if flags & libc::NFT_SET_CONSTANT != 0 {
                    a.int(NFTA_SET_DESC_SIZE, elements.len() as c_int);
                }
                if key.len() > 1 {
                    a.nest(NFTA_SET_DESC_CONCAT, |a| {
                        for t in key {
                            a.nest(NFTA_LIST_ELEM, |a| {
                                a.int(NFTA_SET_FIELD_LEN, t.len as c_int);
                            });
                        }
                    });
                }
            })
            .bytes(NFTA_SET_USERDATA, &[byte_order(0, key), byte_order(1, value)].concat());
        });
        for (i, chunk) in elements.chunks(ELEMENTS_PER_MESSAGE).enumerate() {
            let first = i * ELEMENTS_PER_MESSAGE + 1;
            let subject = format!("set {name}, elements {first} to {}", first + chunk.len() - 1);
            self.batch.push(libc::NFT_MSG_NEWSETELEM, libc::NLM_F_CREATE, subject, |a| {
                a.str(NFTA_SET_ELEM_LIST_TABLE, TABLE).str(NFTA_SET_ELEM_LIST_SET, name);
                a.int(NFTA_SET_ELEM_LIST_SET_ID, set.id).nest(NFTA_SET_ELEM_LIST_ELEMENTS, |a| {
                    for e in chunk {
                        a.nest(NFTA_LIST_ELEM, |a| e.encode(a));
                    }
                });
            });
        }
        set
    }
}

/// The byte order nft shows a key (`kind` 0) or value (1) in: a user data
/// entry of kind, length and enum byteorder (1 host, 2 big-endian).
fn byte_order(kind: u8, types: &[Type]) -> Vec<u8> {
    let order: u32 = if matches!(types, [t] if t.host_order) { 1 } else { 2 };
    [&[kind, 4][..], &order.to_ne_bytes()].concat()
}

/// The expressions of a rule in evaluation order.
#[derive(Default)]
pub struct Rule(Attrs);

impl Rule {
    pub fn new() -> Self {
        Self::default()
    }

    fn expr(mut self, name: &str, data: impl FnOnce(&mut Attrs)) -> Self {
        self.0.nest(NFTA_LIST_ELEM, |a| {
            a.str(NFTA_EXPR_NAME, name).nest(NFTA_EXPR_DATA, data);
        });
        self
    }

    /// Loads NFT_META_`key` into a register.
    pub fn meta(self, key: c_int, dreg: c_int) -> Self {
        self.expr("meta", |a| {
            a.int(NFTA_META_KEY, key).int(NFTA_META_DREG, dreg);
        })
    }

    pub fn set_meta(self, key: c_int, sreg: c_int) -> Self {
        self.expr("meta", |a| {
            a.int(NFTA_META_KEY, key).int(NFTA_META_SREG, sreg);
        })
    }

    /// Loads NFT_CT_`key` into a register.
    pub fn ct(self, key: c_int, dreg: c_int) -> Self {
        self.expr("ct", |a| {
            a.int(NFTA_CT_KEY, key).int(NFTA_CT_DREG, dreg);
        })
    }

    pub fn set_ct(self, key: c_int, sreg: c_int) -> Self {
        self.expr("ct", |a| {
            a.int(NFTA_CT_KEY, key).int(NFTA_CT_SREG, sreg);
        })
    }

    /// Sets the conntrack zone of the original direction only.
    pub fn set_ct_original_zone(self, sreg: c_int) -> Self {
        self.expr("ct", |a| {
            a.int(NFTA_CT_KEY, libc::NFT_CT_ZONE).int(NFTA_CT_SREG, sreg);
            a.bytes(NFTA_CT_DIRECTION, &[IP_CT_DIR_ORIGINAL]);
        })
    }

    /// Masks a register in place.
    pub fn and(self, reg: c_int, mask: u32) -> Self {
        self.expr("bitwise", |a| {
            a.int(NFTA_BITWISE_SREG, reg).int(NFTA_BITWISE_DREG, reg).int(NFTA_BITWISE_LEN, 4);
            for (kind, value) in [(NFTA_BITWISE_MASK, mask), (NFTA_BITWISE_XOR, 0)] {
                a.nest(kind, |a| {
                    a.bytes(NFTA_DATA_VALUE, &value.to_ne_bytes());
                });
            }
        })
    }

    /// Goes on when the register starts with `data`.
    pub fn eq(self, reg: c_int, data: &[u8]) -> Self {
        self.cmp(libc::NFT_CMP_EQ, reg, data)
    }

    /// Goes on when the register does not start with `data`.
    pub fn ne(self, reg: c_int, data: &[u8]) -> Self {
        self.cmp(libc::NFT_CMP_NEQ, reg, data)
    }

    fn cmp(self, op: c_int, reg: c_int, data: &[u8]) -> Self {
        self.expr("cmp", |a| {
            a.int(NFTA_CMP_SREG, reg).int(NFTA_CMP_OP, op).nest(NFTA_CMP_DATA, |a| {
                a.bytes(NFTA_DATA_VALUE, data);
            });
        })
    }

    fn lookup(self, set: &Set, sreg: c_int, extra: impl FnOnce(&mut Attrs)) -> Self {
        self.expr("lookup", |a| {
            extra(a.str(NFTA_LOOKUP_SET, &set.name).int(NFTA_LOOKUP_SET_ID, set.id).int(NFTA_LOOKUP_SREG, sreg));
        })
    }

    /// Goes on when the key starting at `sreg` is in the set.
    pub fn in_set(self, set: &Set, sreg: c_int) -> Self {
        self.lookup(set, sreg, |_| {})
    }

    pub fn not_in_set(self, set: &Set, sreg: c_int) -> Self {
        self.lookup(set, sreg, |a| {
            a.int(NFTA_LOOKUP_FLAGS, libc::NFT_LOOKUP_F_INV);
        })
    }

    /// Loads the map value of the key at `sreg` into `dreg` and goes on when
    /// there is one. Verdict maps go to NFT_REG_VERDICT.
    pub fn map(self, map: &Set, sreg: c_int, dreg: c_int) -> Self {
        self.lookup(map, sreg, |a| {
            a.int(NFTA_LOOKUP_DREG, dreg);
        })
    }

    pub fn immediate(self, dreg: c_int, data: &[u8]) -> Self {
        self.expr("immediate", |a| {
            a.int(NFTA_IMMEDIATE_DREG, dreg).nest(NFTA_IMMEDIATE_DATA, |a| {
                a.bytes(NFTA_DATA_VALUE, data);
            });
        })
    }

    pub fn verdict(self, verdict: Verdict) -> Self {
        self.expr("immediate", |a| {
            a.int(NFTA_IMMEDIATE_DREG, libc::NFT_REG_VERDICT).nest(NFTA_IMMEDIATE_DATA, |a| verdict.encode(a));
        })
    }

    fn payload(self, base: c_int, offset: usize, len: usize, dreg: c_int) -> Self {
        self.expr("payload", |a| {
            a.int(NFTA_PAYLOAD_DREG, dreg).int(NFTA_PAYLOAD_BASE, base);
            a.int(NFTA_PAYLOAD_OFFSET, offset as c_int).int(NFTA_PAYLOAD_LEN, len as c_int);
        })
    }

    /// Loads fields into consecutive registers from `reg(0)`: the layout of a
    /// concatenated set key.
    pub fn load(self, v6: bool, fields: &[Field]) -> Self {
        let mut next = 0;
        fields.iter().fold(self, |rule, &f| {
            let len = f.data_type(v6).len;
            let dreg = reg(next);
            next += len.div_ceil(4);
            let src = if v6 { 8 } else { 12 };
            match f {
                Field::Zone => rule.meta(libc::NFT_META_MARK, dreg).and(dreg, 0xffff),
                Field::CtMark => rule.ct(libc::NFT_CT_MARK, dreg),
                Field::Src => rule.payload(libc::NFT_PAYLOAD_NETWORK_HEADER, src, len, dreg),
                Field::Dst => rule.payload(libc::NFT_PAYLOAD_NETWORK_HEADER, src + len, len, dreg),
                Field::Proto => rule.meta(libc::NFT_META_L4PROTO, dreg),
                Field::Port => rule.payload(libc::NFT_PAYLOAD_TRANSPORT_HEADER, 2, len, dreg),
            }
        })
    }

    /// Loads src . dst . l4proto . dport of the first packet of the connection
    /// from `reg(0)`, whatever the direction of this one.
    pub fn load_original(self, v6: bool) -> Self {
        let (src, dst, words) = if v6 {
            (libc::NFT_CT_SRC_IP6, libc::NFT_CT_DST_IP6, 4)
        } else {
            (libc::NFT_CT_SRC_IP, libc::NFT_CT_DST_IP, 1)
        };
        self.ct_original(src, reg(0))
            .ct_original(dst, reg(words))
            .ct(libc::NFT_CT_PROTOCOL, reg(2 * words))
            .ct_original(libc::NFT_CT_PROTO_DST, reg(2 * words + 1))
    }

    /// Loads the first destination address of the connection.
    pub fn load_original_dst(self, v6: bool, dreg: c_int) -> Self {
        self.ct_original(if v6 { libc::NFT_CT_DST_IP6 } else { libc::NFT_CT_DST_IP }, dreg)
    }

    /// Loads NFT_CT_`key` of the original direction into a register.
    pub fn ct_original(self, key: c_int, dreg: c_int) -> Self {
        self.expr("ct", |a| {
            a.int(NFTA_CT_KEY, key).int(NFTA_CT_DREG, dreg).bytes(NFTA_CT_DIRECTION, &[IP_CT_DIR_ORIGINAL]);
        })
    }

    /// Goes on for packets of one address family. Overwrites `reg(0)`.
    pub fn family(self, v6: bool) -> Self {
        self.meta(libc::NFT_META_NFPROTO, reg(0)).eq(reg(0), &[nfproto(v6) as u8])
    }

    /// Loads the name of the interface that the packet's destination address
    /// and mark route to; empty without one.
    pub fn route_oifname(self, dreg: c_int) -> Self {
        self.expr("fib", |a| {
            a.int(NFTA_FIB_DREG, dreg).int(NFTA_FIB_RESULT, NFT_FIB_RESULT_OIFNAME);
            a.int(NFTA_FIB_FLAGS, NFTA_FIB_F_DADDR | NFTA_FIB_F_MARK);
        })
    }

    /// Loads a random number below `modulus`.
    pub fn random(self, modulus: usize, dreg: c_int) -> Self {
        self.expr("numgen", |a| {
            a.int(NFTA_NG_DREG, dreg).int(NFTA_NG_MODULUS, modulus as c_int).int(NFTA_NG_TYPE, libc::NFT_NG_RANDOM);
        })
    }

    /// Rewrites the destination to the address in a register, and the port to
    /// that in another one if there is one.
    pub fn dnat(self, v6: bool, addr: c_int, port: Option<c_int>) -> Self {
        self.expr("nat", |a| {
            a.int(NFTA_NAT_TYPE, libc::NFT_NAT_DNAT).int(NFTA_NAT_FAMILY, nfproto(v6));
            a.int(NFTA_NAT_REG_ADDR_MIN, addr);
            if let Some(port) = port {
                a.int(NFTA_NAT_REG_PROTO_MIN, port);
            }
        })
    }

    /// Rewrites the source address to the one in a register.
    pub fn snat(self, v6: bool, addr: c_int) -> Self {
        self.expr("nat", |a| {
            a.int(NFTA_NAT_TYPE, libc::NFT_NAT_SNAT).int(NFTA_NAT_FAMILY, nfproto(v6));
            a.int(NFTA_NAT_REG_ADDR_MIN, addr);
        })
    }

    pub fn masquerade(self) -> Self {
        self.expr("masq", |_| {})
    }
}

fn nfproto(v6: bool) -> c_int {
    if v6 { libc::NFPROTO_IPV6 } else { libc::NFPROTO_IPV4 }
}

pub fn octets(addr: IpAddr) -> Vec<u8> {
    match addr {
        IpAddr::V4(a) => a.octets().into(),
        IpAddr::V6(a) => a.octets().into(),
    }
}
