//! Offline dictionary profile. Infer search paths only; never infer a person's identity.
use super::fold::{segment_name_units, UnitKind};
use pinyin::ToPinyin;

pub const PROFILE: &str = "pinyin-0.10.0/phrases-1";
const PHRASES: &[(&str, &str)] = &[
    ("重庆", "chong qing"),
    ("银行", "yin hang"),
    ("行长", "hang zhang"),
    ("长安", "chang an"),
    ("长沙", "chang sha"),
    ("长春", "chang chun"),
    ("厦门", "xia men"),
    ("音乐", "yin yue"),
    ("乐队", "yue dui"),
    ("乐清", "yue qing"),
    ("单元", "dan yuan"),
    ("曾经", "ceng jing"),
    ("解放", "jie fang"),
    ("会计", "kuai ji"),
    ("重阳", "chong yang"),
    ("队长", "dui zhang"),
];
const FAMILY: &[(&str, &str)] = &[
    ("尉迟", "yu chi"),
    ("长孙", "zhang sun"),
    ("单", "shan"),
    ("解", "xie"),
    ("曾", "zeng"),
    ("区", "ou"),
    ("仇", "qiu"),
    ("查", "zha"),
    ("翟", "zhai"),
    ("乐", "yue"),
    ("朴", "piao"),
    ("盖", "ge"),
    ("纪", "ji"),
];

/// At most two complete paths. An unrecognized Han character leaves literal search intact.
pub fn infer(name: &str, kind: &str) -> Vec<String> {
    let units = segment_name_units(name);
    if !units.iter().any(|u| u.kind == UnitKind::Han) {
        return vec![];
    }
    let mut base = Vec::new();
    let mut i = 0;
    while i < units.len() {
        let u = &units[i];
        let text = &name[u.byte_start..u.byte_end];
        if u.kind != UnitKind::Han {
            base.push(text);
            i += 1;
            continue;
        }
        if let Some((phrase, reading)) = PHRASES
            .iter()
            .find(|(p, _)| name[u.byte_start..].starts_with(p))
        {
            base.extend(reading.split_whitespace());
            i += phrase.chars().count();
            continue;
        }
        let Some(py) = text.chars().next().and_then(|c| c.to_pinyin()) else {
            return vec![];
        };
        base.push(py.with_tone());
        i += 1;
    }
    let mut paths = vec![];
    if kind == "nick"
        && (2..=4).contains(&units.len())
        && units.iter().all(|u| u.kind == UnitKind::Han)
        && !PHRASES.iter().any(|(p, _)| name.starts_with(p))
    {
        if let Some((_, reading)) = FAMILY
            .iter()
            .find(|(p, _)| name.starts_with(p) && p.chars().count() < units.len())
        {
            let mut chosen = base.clone();
            for (slot, value) in chosen.iter_mut().zip(reading.split_whitespace()) {
                *slot = value;
            }
            if chosen != base {
                paths.push(chosen.join(" "));
            }
        }
    }
    paths.push(base.join(" "));
    paths
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::contacts::{Alias, Names, Options};
    #[test]
    fn infer_person_and_phrase_readings() {
        for (text, kind, spelling) in [
            ("单文", "nick", "shanwen"),
            ("尉迟远", "nick", "yuchiyuan"),
            ("吕冰", "nick", "lvbing"),
            ("Alice王9号", "remark", "alicewang9hao"),
            ("重庆银行", "group", "cqyh"),
            ("单元测试", "group", "danyuanceshi"),
            ("长沙音乐会", "group", "changshayin yue hui"),
        ] {
            let alias = Alias {
                handle: "one".into(),
                scope: "global".into(),
                kind: kind.into(),
                period: "now".into(),
                name: text.into(),
                readings: infer(text, kind),
            };
            let index = Names::build(vec![alias]).unwrap();
            let options = Options {
                kind: if kind == "group" { "group" } else { "person" }.into(),
                ..Default::default()
            };
            assert_eq!(index.search(spelling, &options).unwrap().len(), 1, "{text}");
        }
        assert_eq!(infer("单元测试", "nick").len(), 1);
        assert!(infer("Alice", "nick").is_empty());
    }
}
