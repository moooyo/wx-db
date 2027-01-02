//! Merged-forward (`<recorditem>` / `<recordinfo>`) recursive chat record and media ref parsers.
use quick_xml::{events::Event, Reader};

/// Extract outer title and structured forwarded chat items from a `(49, 19)` merged-forward XML,
/// recursively unpacking nested `<recorditem><![CDATA[<recordinfo>...</recordinfo>]]></recorditem>`
/// as well as directly nested `<recordxml><recordinfo><datalist><dataitem>` trees.
pub fn extract_forwarded_record(xml: &str) -> (Option<String>, Vec<serde_json::Value>) {
    let mut reader = Reader::from_str(xml);
    let mut stack = Vec::new();
    let mut xml_depth = 0usize;
    let mut outer_title = None;
    let mut recorditem_xml = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                xml_depth = xml_depth.saturating_add(1);
                if xml_depth <= MAX_XML_TAG_DEPTH {
                    let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                    stack.push(tag);
                }
            }
            Ok(Event::End(_)) => {
                if xml_depth <= MAX_XML_TAG_DEPTH {
                    stack.pop();
                }
                xml_depth = xml_depth.saturating_sub(1);
            }
            Ok(Event::Text(e)) if xml_depth <= MAX_XML_TAG_DEPTH => {
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        if stack.last().map(String::as_str) == Some("recorditem") {
                            recorditem_xml.push_str(s);
                        } else if stack.ends_with(&["appmsg".into(), "title".into()])
                            && outer_title.is_none()
                        {
                            outer_title = Some(s.to_string());
                        }
                    }
                }
            }
            Ok(Event::CData(e)) if xml_depth <= MAX_XML_TAG_DEPTH => {
                let raw = String::from_utf8_lossy(e.as_ref());
                let s = raw.trim();
                if !s.is_empty() {
                    if stack.last().map(String::as_str) == Some("recorditem") {
                        recorditem_xml.push_str(s);
                    } else if stack.ends_with(&["appmsg".into(), "title".into()])
                        && outer_title.is_none()
                    {
                        outer_title = Some(s.to_string());
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    let mut total_items = 0usize;
    let items = if !recorditem_xml.is_empty() {
        parse_recordinfo_items_depth(&recorditem_xml, 0, &mut total_items)
    } else {
        parse_recordinfo_items_depth(xml, 0, &mut total_items)
    };
    let title = outer_title.or_else(|| {
        let trimmed = xml.trim_start();
        if trimmed.starts_with('<') || !items.is_empty() {
            Some("[聊天记录]".to_string())
        } else {
            None
        }
    });
    (title, items)
}

const MAX_FORWARD_NESTING_DEPTH: usize = 12;
const MAX_FORWARD_ITEMS: usize = 500;
const MAX_XML_TAG_DEPTH: usize = 256;

#[derive(Default)]
struct ForwardItemFrame {
    datatype: String,
    dataid: String,
    sender: String,
    time: String,
    title: String,
    desc: String,
    url: String,
    ext: String,
    nested_recorditem_xml: String,
    nested_title: String,
    children: Vec<serde_json::Value>,
    in_recordinfo: bool,
}

impl ForwardItemFrame {
    fn into_json(mut self, depth: usize, total_items: &mut usize) -> Option<serde_json::Value> {
        if !self.nested_recorditem_xml.is_empty()
            && depth + 1 < MAX_FORWARD_NESTING_DEPTH
            && *total_items < MAX_FORWARD_ITEMS
        {
            let mut from_cdata =
                parse_recordinfo_items_depth(&self.nested_recorditem_xml, depth + 1, total_items);
            self.children.append(&mut from_cdata);
        }

        let is_nested = self.datatype == "17" || !self.children.is_empty();
        let is_link = self.datatype == "5" || !self.url.is_empty();

        let primary_title = if !self.title.is_empty() {
            self.title.clone()
        } else if !self.nested_title.is_empty() {
            self.nested_title.clone()
        } else {
            String::new()
        };

        let text = if is_link {
            if !primary_title.is_empty() {
                primary_title.clone()
            } else if !self.desc.is_empty() {
                self.desc.clone()
            } else {
                "[链接]".to_string()
            }
        } else if is_nested {
            if !self.desc.is_empty() {
                self.desc.clone()
            } else if !primary_title.is_empty() {
                primary_title.clone()
            } else {
                "[聊天记录]".to_string()
            }
        } else if !self.desc.is_empty() {
            self.desc.clone()
        } else if !primary_title.is_empty() {
            primary_title.clone()
        } else {
            match self.datatype.as_str() {
                "2" => "[图片]".to_string(),
                "3" => "[语音]".to_string(),
                "4" => "[视频]".to_string(),
                "5" => "[链接]".to_string(),
                "8" => "[文件]".to_string(),
                "17" => "[聊天记录]".to_string(),
                "19" => "[小程序]".to_string(),
                "22" | "23" => "[视频号]".to_string(),
                _ => String::new(),
            }
        };

        if text.is_empty() && self.sender.is_empty() && self.children.is_empty() {
            return None;
        }

        let mut obj = serde_json::Map::new();
        obj.insert("sender".into(), serde_json::Value::String(self.sender));
        obj.insert("time".into(), serde_json::Value::String(self.time));
        obj.insert("text".into(), serde_json::Value::String(text));
        if !self.datatype.is_empty() {
            obj.insert("datatype".into(), serde_json::Value::String(self.datatype));
        }
        if !self.dataid.is_empty() {
            obj.insert("dataid".into(), serde_json::Value::String(self.dataid));
        }
        if !primary_title.is_empty() {
            obj.insert("title".into(), serde_json::Value::String(primary_title));
        }
        if is_link && !self.desc.is_empty() && self.desc != self.title {
            obj.insert("desc".into(), serde_json::Value::String(self.desc));
        }
        if !self.url.is_empty() {
            obj.insert("url".into(), serde_json::Value::String(self.url));
        }
        if !self.ext.is_empty() {
            obj.insert("ext".into(), serde_json::Value::String(self.ext));
        }
        if !self.children.is_empty() {
            obj.insert("items".into(), serde_json::Value::Array(self.children));
        }
        Some(serde_json::Value::Object(obj))
    }
}

fn parse_recordinfo_items_depth(
    inner_xml: &str,
    depth: usize,
    total_items: &mut usize,
) -> Vec<serde_json::Value> {
    if depth >= MAX_FORWARD_NESTING_DEPTH
        || *total_items >= MAX_FORWARD_ITEMS
        || inner_xml.trim().is_empty()
    {
        return Vec::new();
    }
    let mut reader = Reader::from_str(inner_xml);
    let mut stack: Vec<String> = Vec::new();
    let mut xml_depth = 0usize;
    let mut frames: Vec<ForwardItemFrame> = Vec::new();
    let mut skipped_dataitem_depth = 0usize;
    let mut items: Vec<serde_json::Value> = Vec::new();
    let mut buf = Vec::new();

    let feed_text = |stack: &[String], frames: &mut [ForwardItemFrame], s: &str| {
        let Some(frame) = frames.last_mut() else {
            return;
        };
        let Some(cur_tag) = stack.last().map(String::as_str) else {
            return;
        };
        match cur_tag {
            "recorditem" => frame.nested_recorditem_xml.push_str(s),
            "sourcename" if frame.sender.is_empty() => frame.sender = s.to_string(),
            "sourcetime" if frame.time.is_empty() => frame.time = s.to_string(),
            "datatitle" if frame.title.is_empty() => frame.title = s.to_string(),
            "datadesc" if frame.desc.is_empty() => frame.desc = s.to_string(),
            "title" if frame.in_recordinfo && frame.nested_title.is_empty() => {
                frame.nested_title = s.to_string();
            }
            "link" if frame.url.is_empty() => frame.url = s.to_string(),
            "datafmt" if frame.ext.is_empty() => frame.ext = s.to_string(),
            _ => {}
        }
    };

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                xml_depth = xml_depth.saturating_add(1);
                if xml_depth <= MAX_XML_TAG_DEPTH {
                    let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                    if tag == "dataitem" {
                        if skipped_dataitem_depth > 0
                            || depth + frames.len() >= MAX_FORWARD_NESTING_DEPTH
                            || *total_items >= MAX_FORWARD_ITEMS
                        {
                            skipped_dataitem_depth = skipped_dataitem_depth.saturating_add(1);
                        } else {
                            *total_items += 1;
                            let mut frame = ForwardItemFrame::default();
                            for a in e.attributes().flatten() {
                                if a.key.as_ref().eq_ignore_ascii_case(b"datatype") {
                                    frame.datatype = String::from_utf8_lossy(&a.value).into_owned();
                                } else if a.key.as_ref().eq_ignore_ascii_case(b"dataid") {
                                    frame.dataid = String::from_utf8_lossy(&a.value).into_owned();
                                }
                            }
                            frames.push(frame);
                        }
                    } else if tag == "recordinfo" && skipped_dataitem_depth == 0 {
                        if let Some(frame) = frames.last_mut() {
                            frame.in_recordinfo = true;
                        }
                    }
                    stack.push(tag);
                }
            }
            Ok(Event::End(e)) => {
                if xml_depth <= MAX_XML_TAG_DEPTH {
                    let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                    if tag == "dataitem" {
                        if skipped_dataitem_depth > 0 {
                            skipped_dataitem_depth -= 1;
                        } else if let Some(frame) = frames.pop() {
                            if let Some(val) = frame.into_json(depth + frames.len(), total_items) {
                                if let Some(parent) = frames.last_mut() {
                                    parent.children.push(val);
                                } else {
                                    items.push(val);
                                }
                            }
                        }
                    } else if tag == "recordinfo" && skipped_dataitem_depth == 0 {
                        if let Some(frame) = frames.last_mut() {
                            frame.in_recordinfo = false;
                        }
                    }
                    stack.pop();
                }
                xml_depth = xml_depth.saturating_sub(1);
            }
            Ok(Event::Text(e)) if xml_depth <= MAX_XML_TAG_DEPTH && skipped_dataitem_depth == 0 => {
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        feed_text(&stack, &mut frames, s);
                    }
                }
            }
            Ok(Event::CData(e)) if xml_depth <= MAX_XML_TAG_DEPTH && skipped_dataitem_depth == 0 => {
                let raw = String::from_utf8_lossy(e.as_ref());
                let s = raw.trim();
                if !s.is_empty() {
                    feed_text(&stack, &mut frames, s);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    items
}

/// Media or file reference extracted recursively from a `(49, 19)` merged-forward XML
/// (including nested `<recordxml>` and CDATA `<recorditem>` layers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardedMediaRef {
    pub dataid: String,
    pub datatype: String,
    pub fullmd5: Option<String>,
    pub thumb_md5: Option<String>,
    pub filename: Option<String>,
}

/// Recursively collect all image (`2`), voice (`3`), video (`4`), and file (`8`) media
/// references from a `(49, 19)` merged-forward XML payload.
pub fn extract_forwarded_media_refs(xml: &str) -> Vec<ForwardedMediaRef> {
    let mut reader = Reader::from_str(xml);
    let mut stack = Vec::new();
    let mut xml_depth = 0usize;
    let mut recorditem_xml = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                xml_depth = xml_depth.saturating_add(1);
                if xml_depth <= MAX_XML_TAG_DEPTH {
                    stack.push(String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase());
                }
            }
            Ok(Event::End(_)) => {
                if xml_depth <= MAX_XML_TAG_DEPTH {
                    stack.pop();
                }
                xml_depth = xml_depth.saturating_sub(1);
            }
            Ok(Event::Text(e)) if xml_depth <= MAX_XML_TAG_DEPTH => {
                if stack.last().map(String::as_str) == Some("recorditem") {
                    if let Ok(t) = e.unescape() {
                        recorditem_xml.push_str(t.trim());
                    }
                }
            }
            Ok(Event::CData(e)) if xml_depth <= MAX_XML_TAG_DEPTH => {
                if stack.last().map(String::as_str) == Some("recorditem") {
                    recorditem_xml.push_str(String::from_utf8_lossy(e.as_ref()).trim());
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    let mut out = Vec::new();
    if !recorditem_xml.is_empty() {
        collect_forwarded_media_depth(&recorditem_xml, 0, &mut out);
    } else {
        collect_forwarded_media_depth(xml, 0, &mut out);
    }
    out
}

#[derive(Default)]
struct MediaRefFrame {
    datatype: String,
    dataid: String,
    fullmd5: String,
    thumb_md5: String,
    filename: String,
    nested_recorditem_xml: String,
}

fn collect_forwarded_media_depth(inner_xml: &str, depth: usize, out: &mut Vec<ForwardedMediaRef>) {
    if depth >= MAX_FORWARD_NESTING_DEPTH
        || out.len() >= MAX_FORWARD_ITEMS
        || inner_xml.trim().is_empty()
    {
        return;
    }
    let mut reader = Reader::from_str(inner_xml);
    let mut stack: Vec<String> = Vec::new();
    let mut xml_depth = 0usize;
    let mut frames: Vec<MediaRefFrame> = Vec::new();
    let mut skipped_dataitem_depth = 0usize;
    let mut buf = Vec::new();

    let feed = |stack: &[String], frames: &mut [MediaRefFrame], s: &str| {
        let Some(frame) = frames.last_mut() else {
            return;
        };
        let Some(tag) = stack.last().map(String::as_str) else {
            return;
        };
        match tag {
            "recorditem" => frame.nested_recorditem_xml.push_str(s),
            "fullmd5" | "md5" if frame.fullmd5.is_empty() => frame.fullmd5 = s.to_ascii_lowercase(),
            "thumbfullmd5" | "thumbmd5" if frame.thumb_md5.is_empty() => {
                frame.thumb_md5 = s.to_ascii_lowercase();
            }
            "datatitle" if frame.filename.is_empty() => frame.filename = s.to_string(),
            _ => {}
        }
    };

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                xml_depth = xml_depth.saturating_add(1);
                if xml_depth <= MAX_XML_TAG_DEPTH {
                    let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                    if tag == "dataitem" {
                        if skipped_dataitem_depth > 0
                            || depth + frames.len() >= MAX_FORWARD_NESTING_DEPTH
                            || out.len() >= MAX_FORWARD_ITEMS
                        {
                            skipped_dataitem_depth = skipped_dataitem_depth.saturating_add(1);
                        } else {
                            let mut frame = MediaRefFrame::default();
                            for a in e.attributes().flatten() {
                                if a.key.as_ref().eq_ignore_ascii_case(b"datatype") {
                                    frame.datatype = String::from_utf8_lossy(&a.value).into_owned();
                                } else if a.key.as_ref().eq_ignore_ascii_case(b"dataid") {
                                    frame.dataid = String::from_utf8_lossy(&a.value).into_owned();
                                }
                            }
                            frames.push(frame);
                        }
                    }
                    stack.push(tag);
                }
            }
            Ok(Event::End(e)) => {
                if xml_depth <= MAX_XML_TAG_DEPTH {
                    let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                    if tag == "dataitem" {
                        if skipped_dataitem_depth > 0 {
                            skipped_dataitem_depth -= 1;
                        } else if let Some(frame) = frames.pop() {
                            if out.len() < MAX_FORWARD_ITEMS
                                && matches!(frame.datatype.as_str(), "2" | "3" | "4" | "8")
                                && (!frame.dataid.is_empty()
                                    || !frame.fullmd5.is_empty()
                                    || !frame.thumb_md5.is_empty()
                                    || !frame.filename.is_empty())
                            {
                                out.push(ForwardedMediaRef {
                                    dataid: frame.dataid,
                                    datatype: frame.datatype,
                                    fullmd5: (!frame.fullmd5.is_empty()).then_some(frame.fullmd5),
                                    thumb_md5: (!frame.thumb_md5.is_empty())
                                        .then_some(frame.thumb_md5),
                                    filename: (!frame.filename.is_empty())
                                        .then_some(frame.filename),
                                });
                            }
                            let child_depth = depth + frames.len() + 1;
                            if !frame.nested_recorditem_xml.is_empty()
                                && child_depth < MAX_FORWARD_NESTING_DEPTH
                                && out.len() < MAX_FORWARD_ITEMS
                            {
                                collect_forwarded_media_depth(
                                    &frame.nested_recorditem_xml,
                                    child_depth,
                                    out,
                                );
                            }
                        }
                    }
                    stack.pop();
                }
                xml_depth = xml_depth.saturating_sub(1);
            }
            Ok(Event::Text(e)) if xml_depth <= MAX_XML_TAG_DEPTH && skipped_dataitem_depth == 0 => {
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        feed(&stack, &mut frames, s);
                    }
                }
            }
            Ok(Event::CData(e)) if xml_depth <= MAX_XML_TAG_DEPTH && skipped_dataitem_depth == 0 => {
                let raw = String::from_utf8_lossy(e.as_ref());
                let s = raw.trim();
                if !s.is_empty() {
                    feed(&stack, &mut frames, s);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
}
