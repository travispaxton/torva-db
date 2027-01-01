wit_bindgen::generate!({ path: "class.wit", world: "shared-class" });

use exports::torva_db::trigger::class_prices::{Decimal, Guest, Time};

struct Prices;

impl Guest for Prices {
    fn with_cents(price: Decimal) -> Decimal {
        let whole = price.decimal.split('.').next().unwrap_or_default();
        Decimal { decimal: format!("{whole}.99") }
    }

    fn longest(texts: Vec<String>) -> Option<String> {
        texts.into_iter().max_by_key(|text| text.len())
    }

    fn from(type_: u8, big: Option<u64>) -> Vec<i64> {
        vec![-i64::from(type_), big.map_or(0, |value| value as i64)]
    }

    fn check(ok: bool) {
        assert!(ok);
    }

    fn every(a: i8, b: i16, c: i32, d: u16, e: u32, f: f32, g: Option<Time>) -> String {
        let time = g.map_or("-".to_string(), |given| given.time);
        format!("{a},{b},{c},{d},{e},{f},{time}")
    }

    fn size(data: Vec<u8>) -> u64 {
        data.len() as u64
    }
}

export!(Prices);
