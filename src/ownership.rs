// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! zkLicensing's "I own this license" signature (`ActivationMessage` of the
//! zklicensing SDK): Schnorr over Pallas with Poseidon, as in o1js.
//!
//! The same file is in `mlestalk-core`, which signs, and in `mles`, which
//! verifies. Keep them equal.

use crate::poseidon_params::{MDS, ROUND_CONSTANTS, SIGNATURE_STATE};
use pasta_curves::arithmetic::CurveAffine;
use pasta_curves::group::Curve;
use pasta_curves::group::ff::{Field, PrimeField};
use pasta_curves::pallas::{Affine, Base, Point, Scalar};

const TAG_ACTIVATION: u64 = 1;
const PUBLIC_KEY_PREFIX: [u8; 3] = [0xcb, 1, 1];
const SIGNATURE_PREFIX: [u8; 2] = [0x9a, 1];

type State = [Base; 3];

fn permute(state: &mut State) {
    for constants in &ROUND_CONSTANTS {
        let powers = state.map(|x| {
            let x2 = x.square();
            x2.square() * x2 * x
        });
        for i in 0..3 {
            state[i] = Base::from_raw(constants[i]);
            for j in 0..3 {
                state[i] += Base::from_raw(MDS[i][j]) * powers[j];
            }
        }
    }
}

fn poseidon(mut state: State, input: &[Base]) -> Base {
    for block in input.chunks(2) {
        for (s, x) in state.iter_mut().zip(block) {
            *s += x;
        }
        permute(&mut state);
    }
    state[0]
}

/// Mina's generator. It differs from the one of `pasta_curves`.
fn generator() -> Point {
    let y = [
        0x19cf_7a23_caed_2abb_u64,
        0x8f65_5bd4_333d_4771,
        0x53df_a9f0_6378_ee54,
        0x1b74_b5a3_0a12_937c,
    ];
    Affine::from_xy(Base::ONE, Base::from_raw(y))
        .unwrap()
        .into()
}

/// A Mina public key, which is also how zkApp addresses are written.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PublicKey {
    x: Base,
    y: Base,
}

impl PublicKey {
    pub fn from_base58(text: &str) -> Option<Self> {
        let b = bs58::decode(text).with_check(None).into_vec().ok()?;
        let b = b.strip_prefix(&PUBLIC_KEY_PREFIX)?;
        let (x, odd) = b.split_first_chunk::<32>()?;
        let x = Option::<Base>::from(Base::from_repr(*x))?;
        let y = Option::<Base>::from((x.square() * x + Base::from(5)).sqrt())?;
        let y = match odd {
            [0] => even(y),
            [1] => -even(y),
            _ => return None,
        };
        Some(PublicKey { x, y })
    }

    pub fn to_base58(self) -> String {
        let mut b = PUBLIC_KEY_PREFIX.to_vec();
        b.extend_from_slice(&self.x.to_repr());
        b.push(is_odd(&self.y).into());
        bs58::encode(b).with_check().into_string()
    }

    pub(crate) fn fields(&self) -> [Base; 2] {
        [self.x, Base::from(u64::from(is_odd(&self.y)))]
    }

    /// The hash under which the license of this owner is on the chain, as the
    /// decimal number that zkLicensing uses.
    pub fn license_hash(&self) -> String {
        decimal(self.hash())
    }

    pub(crate) fn hash(&self) -> Base {
        poseidon([Base::ZERO; 3], &self.fields())
    }

    fn of(point: Point) -> Option<Self> {
        let c = Option::<pasta_curves::arithmetic::Coordinates<Affine>>::from(
            point.to_affine().coordinates(),
        )?;
        Some(PublicKey {
            x: *c.x(),
            y: *c.y(),
        })
    }

    /// Whether the owner of this key signed `nonce` for the app at `app`.
    pub fn verify(&self, app: &PublicKey, nonce: &[u8; 31], signature: &str) -> bool {
        let check = || {
            let b = bs58::decode(signature).with_check(None).into_vec().ok()?;
            let b: &[u8; 64] = b.strip_prefix(&SIGNATURE_PREFIX)?.try_into().ok()?;
            let r = Option::<Base>::from(Base::from_repr(b[..32].try_into().ok()?))?;
            let s = Option::<Scalar>::from(Scalar::from_repr(b[32..].try_into().ok()?))?;
            let point: Point = Option::<Affine>::from(Affine::from_xy(self.x, self.y))?.into();
            let e = challenge(self, &activation(self, app, nonce), r);
            let found = PublicKey::of(generator() * s - point * e)?;
            Some(found.x == r && !is_odd(&found.y))
        };
        check().unwrap_or(false)
    }
}

/// Signs `nonce` for the app at `app`. `k` must be random and secret.
pub fn sign(secret: &Scalar, app: &PublicKey, nonce: &[u8; 31], k: Scalar) -> Option<String> {
    let owner = public_key(secret)?;
    sign_fields(secret, &activation(&owner, app, nonce), k)
}

/// Signs any message, as `Signature.create()` of o1js. `k` must be random and secret.
pub(crate) fn sign_fields(secret: &Scalar, message: &[Base], k: Scalar) -> Option<String> {
    let owner = public_key(secret)?;
    let r = PublicKey::of(generator() * k)?;
    let k = if is_odd(&r.y) { -k } else { k };
    let s = challenge(&owner, message, r.x) * secret + k;
    let b = [&SIGNATURE_PREFIX[..], &r.x.to_repr(), &s.to_repr()].concat();
    Some(bs58::encode(b).with_check().into_string())
}

pub fn public_key(secret: &Scalar) -> Option<PublicKey> {
    PublicKey::of(generator() * secret)
}

fn activation(owner: &PublicKey, app: &PublicKey, nonce: &[u8; 31]) -> [Base; 5] {
    let [app_x, app_odd] = app.fields();
    let mut n = [0; 32];
    n[..31].copy_from_slice(nonce);
    let nonce = Base::from_repr(n).expect("31 bytes are always in the field");
    let tag = Base::from(TAG_ACTIVATION);
    [tag, owner.hash(), nonce, app_x, app_odd]
}

fn challenge(owner: &PublicKey, message: &[Base], r: Base) -> Scalar {
    let input = [message, &[owner.x, owner.y, r]].concat();
    let h = poseidon(SIGNATURE_STATE.map(Base::from_raw), &input);
    // The scalar field is the larger one
    Scalar::from_repr(h.to_repr()).expect("the hash is in the scalar field")
}

fn is_odd(x: &Base) -> bool {
    x.to_repr()[0] & 1 == 1
}

fn even(y: Base) -> Base {
    if is_odd(&y) { -y } else { y }
}

fn decimal(x: Base) -> String {
    let mut n = x.to_repr();
    let mut digits = Vec::new();
    while n.iter().any(|&b| b != 0) {
        let mut rest = 0;
        for b in n.iter_mut().rev() {
            let v = rest * 256 + u32::from(*b);
            *b = (v / 10) as u8;
            rest = v % 10;
        }
        digits.push(char::from(b'0' + rest as u8));
    }
    if digits.is_empty() {
        digits.push('0');
    }
    digits.iter().rev().collect()
}
