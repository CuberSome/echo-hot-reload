//! Java class 文件 ABI（对外结构）解析与结构变更描述。
//!
//! 热替换只能替换方法体：新增/删除字段或方法、方法签名/修饰符变化、父类/接口/注解等
//! 结构属性变化都无法在标准 JVM 上完成。这里在插件侧直接解析 class 文件，忽略方法体
//! `Code` 属性与编译器生成的合成成员（如 lambda 方法、`$assertionsDisabled` 字段），
//! 把其余结构规范化成可比较的文本，供编译前后对比并决定「热更新」还是「快速重启」。
use super::stable_hash128;

/// 一个 class 的结构摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ClassAbi {
    /// 类内部名（如 `com/example/Foo`）。
    pub(super) name: String,
    /// 规范化 ABI 文本；同一行只包含结构信息，不包含方法体。
    pub(super) text: String,
}

enum Cp {
    Utf8(String),
    Class(u16),
    Other,
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn need(&self, n: usize) -> Result<(), String> {
        if self.pos.checked_add(n).is_some_and(|end| end <= self.data.len()) {
            Ok(())
        } else {
            Err("class 文件被截断".into())
        }
    }

    fn u1(&mut self) -> Result<u8, String> {
        self.need(1)?;
        let value = self.data[self.pos];
        self.pos += 1;
        Ok(value)
    }

    fn u2(&mut self) -> Result<u16, String> {
        self.need(2)?;
        let value = u16::from_be_bytes([self.data[self.pos], self.data[self.pos + 1]]);
        self.pos += 2;
        Ok(value)
    }

    fn u4(&mut self) -> Result<u32, String> {
        self.need(4)?;
        let value = u32::from_be_bytes([
            self.data[self.pos],
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
        ]);
        self.pos += 4;
        Ok(value)
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8], String> {
        self.need(n)?;
        let value = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(value)
    }

    fn skip(&mut self, n: usize) -> Result<(), String> {
        self.bytes(n).map(|_| ())
    }
}

/// 参与结构比较的类级属性。`BootstrapMethods` 会随 lambda/字符串拼接的方法体变化，
/// `SourceFile`/`SourceDebugExtension` 与类结构无关，因此都不纳入比较。
const CLASS_ATTRS: &[&str] = &[
    "Signature",
    "InnerClasses",
    "EnclosingMethod",
    "NestHost",
    "NestMembers",
    "PermittedSubclasses",
    "Record",
    "RuntimeVisibleAnnotations",
    "RuntimeInvisibleAnnotations",
    "RuntimeVisibleTypeAnnotations",
    "RuntimeInvisibleTypeAnnotations",
    "Deprecated",
];

const FIELD_ATTRS: &[&str] = &[
    "ConstantValue",
    "Signature",
    "RuntimeVisibleAnnotations",
    "RuntimeInvisibleAnnotations",
    "RuntimeVisibleTypeAnnotations",
    "RuntimeInvisibleTypeAnnotations",
    "Deprecated",
];

const METHOD_ATTRS: &[&str] = &[
    "Exceptions",
    "Signature",
    "AnnotationDefault",
    "RuntimeVisibleAnnotations",
    "RuntimeInvisibleAnnotations",
    "RuntimeVisibleParameterAnnotations",
    "RuntimeInvisibleParameterAnnotations",
    "RuntimeVisibleTypeAnnotations",
    "RuntimeInvisibleTypeAnnotations",
    "Deprecated",
];

fn parse_constant_pool(r: &mut Reader<'_>) -> Result<Vec<Cp>, String> {
    let count = r.u2()? as usize;
    if count == 0 {
        return Err("常量池计数为 0".into());
    }
    let mut cp = Vec::with_capacity(count);
    cp.push(Cp::Other); // 1-based 索引，0 号占位
    let mut i = 1usize;
    while i < count {
        let tag = r.u1()?;
        let entry = match tag {
            1 => {
                let len = r.u2()? as usize;
                let bytes = r.bytes(len)?;
                Cp::Utf8(String::from_utf8_lossy(bytes).into_owned())
            }
            3 | 4 => {
                r.bytes(4)?;
                Cp::Other
            }
            5 | 6 => {
                // Long/Double 占两个常量池槽位。
                r.bytes(8)?;
                cp.push(Cp::Other);
                i += 1;
                if i >= count {
                    break;
                }
                Cp::Other
            }
            7 => Cp::Class(r.u2()?),
            8 | 16 | 19 | 20 => {
                r.bytes(2)?;
                Cp::Other
            }
            9 | 10 | 11 | 12 | 17 | 18 => {
                r.bytes(4)?;
                Cp::Other
            }
            15 => {
                r.bytes(3)?;
                Cp::Other
            }
            _ => return Err(format!("不支持的常量池标签 {tag}")),
        };
        cp.push(entry);
        i += 1;
    }
    Ok(cp)
}

fn utf8_at(cp: &[Cp], index: u16) -> Result<&str, String> {
    match cp.get(index as usize) {
        Some(Cp::Utf8(value)) => Ok(value.as_str()),
        _ => Err(format!("常量池 #{index} 不是 Utf8")),
    }
}

fn class_at(cp: &[Cp], index: u16) -> Result<&str, String> {
    match cp.get(index as usize) {
        Some(Cp::Class(name_index)) => utf8_at(cp, *name_index),
        _ => Err(format!("常量池 #{index} 不是 Class")),
    }
}

fn hash_parts(parts: &[&[u8]]) -> String {
    let mut text = String::new();
    for part in parts {
        // 用长度前缀避免 [a,bc] 与 [ab,c] 碰撞。
        text.push_str(&part.len().to_string());
        text.push(':');
        text.push_str(&String::from_utf8_lossy(part));
        text.push('|');
    }
    let (a, b) = stable_hash128(&text);
    format!("{a:016x}{b:016x}")
}

struct MemberAttrs {
    hash: String,
}

/// 读取成员/类的属性；`keep` 返回 true 的属性才纳入 ABI 哈希。
fn read_selected_attrs(
    r: &mut Reader<'_>,
    cp: &[Cp],
    keep: &dyn Fn(&str) -> bool,
) -> Result<MemberAttrs, String> {
    let count = r.u2()? as usize;
    let mut parts: Vec<Vec<u8>> = Vec::new();
    for _ in 0..count {
        let name_index = r.u2()?;
        let name = utf8_at(cp, name_index)?.to_owned();
        let len = r.u4()? as usize;
        let data = r.bytes(len)?;
        if keep(&name) {
            parts.push(name.into_bytes());
            parts.push(data.to_vec());
        }
    }
    let slices: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
    Ok(MemberAttrs { hash: hash_parts(&slices) })
}

/// 解析 class 字节，得到不含方法体的结构摘要。
pub(super) fn class_abi(bytes: &[u8]) -> Result<ClassAbi, String> {
    let mut r = Reader::new(bytes);
    if r.u4()? != 0xCAFE_BABE {
        return Err("不是 Java class 文件（魔数不符）".into());
    }
    r.skip(4)?; // minor_version + major_version
    let cp = parse_constant_pool(&mut r)?;
    let access = r.u2()?;
    let this_class = r.u2()?;
    let super_class = r.u2()?;
    let name = class_at(&cp, this_class)?.to_owned();
    let super_name = if super_class == 0 {
        String::new()
    } else {
        class_at(&cp, super_class)?.to_owned()
    };
    let interface_count = r.u2()? as usize;
    let mut interfaces = Vec::with_capacity(interface_count);
    for _ in 0..interface_count {
        let index = r.u2()?;
        interfaces.push(class_at(&cp, index)?.to_owned());
    }
    interfaces.sort();

    let fields_count = r.u2()? as usize;
    let mut field_lines = Vec::with_capacity(fields_count);
    for _ in 0..fields_count {
        let flags = r.u2()?;
        let name_index = r.u2()?;
        let desc_index = r.u2()?;
        let attrs = read_selected_attrs(&mut r, &cp, &|name| FIELD_ATTRS.contains(&name))?;
        // 跳过编译器生成的合成字段（如 `$assertionsDisabled`、switch 映射表），
        // 它们随方法体改动增减，不代表用户可见结构变化。
        if flags & 0x1000 != 0 {
            continue;
        }
        let field_name = utf8_at(&cp, name_index)?;
        let descriptor = utf8_at(&cp, desc_index)?;
        field_lines.push(format!(
            "field {field_name} {descriptor} flags={flags:04x} attrs={}",
            attrs.hash
        ));
    }
    field_lines.sort();

    let methods_count = r.u2()? as usize;
    let mut method_lines = Vec::with_capacity(methods_count);
    for _ in 0..methods_count {
        let flags = r.u2()?;
        let name_index = r.u2()?;
        let desc_index = r.u2()?;
        // Code 属性不参与 ABI；其余列出的属性参与结构比较。
        let attrs = read_selected_attrs(&mut r, &cp, &|name| METHOD_ATTRS.contains(&name))?;
        if flags & 0x1000 != 0 {
            continue;
        }
        let method_name = utf8_at(&cp, name_index)?;
        let descriptor = utf8_at(&cp, desc_index)?;
        method_lines.push(format!(
            "method {method_name} {descriptor} flags={flags:04x} attrs={}",
            attrs.hash
        ));
    }
    method_lines.sort();

    let class_attrs = read_selected_attrs(&mut r, &cp, &|name| CLASS_ATTRS.contains(&name))?;
    let mut lines = Vec::with_capacity(1 + field_lines.len() + method_lines.len());
    lines.push(format!(
        "class {name} flags={access:04x} super={super_name} interfaces=[{}] attrs={}",
        interfaces.join(","),
        class_attrs.hash
    ));
    lines.extend(field_lines);
    lines.extend(method_lines);
    Ok(ClassAbi {
        name,
        text: lines.join("\n"),
    })
}

/// 类内部名转显示名（`a/b/C` → `a.b.C`）。
pub(super) fn display_name(internal: &str) -> String {
    internal.replace('/', ".")
}

fn descriptor_types(desc: &str) -> Vec<String> {
    let chars: Vec<char> = desc.chars().collect();
    let mut out = Vec::new();
    let mut i = 1usize; // 跳过 '('
    while i < chars.len() && chars[i] != ')' {
        let mut array = 0usize;
        while i < chars.len() && chars[i] == '[' {
            array += 1;
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let mut ty = match chars[i] {
            'V' => "void".to_owned(),
            'Z' => "boolean".to_owned(),
            'B' => "byte".to_owned(),
            'C' => "char".to_owned(),
            'S' => "short".to_owned(),
            'I' => "int".to_owned(),
            'J' => "long".to_owned(),
            'F' => "float".to_owned(),
            'D' => "double".to_owned(),
            'L' => {
                let start = i + 1;
                let mut end = start;
                while end < chars.len() && chars[end] != ';' {
                    end += 1;
                }
                let value: String = chars[start..end].iter().collect();
                i = end;
                value.replace('/', ".")
            }
            other => other.to_string(),
        };
        i += 1;
        for _ in 0..array {
            ty.push_str("[]");
        }
        out.push(ty);
    }
    out
}

fn pretty_method(name: &str, desc: &str) -> String {
    let params = descriptor_types(desc);
    format!("{name}({})", params.join(","))
}

fn split_member(line: &str) -> Option<(&str, &str, &str)> {
    let mut parts = line.splitn(4, ' ');
    let kind = parts.next()?;
    let name = parts.next()?;
    let desc = parts.next()?;
    Some((kind, name, desc))
}

/// 比较两份 ABI 文本，返回面向用户的结构变更原因（同一行集合相同则返回空）。
pub(super) fn describe_changes(old: &str, new: &str) -> Vec<String> {
    let old_lines: Vec<&str> = old.lines().filter(|line| !line.is_empty()).collect();
    let new_lines: Vec<&str> = new.lines().filter(|line| !line.is_empty()).collect();
    if old_lines == new_lines {
        return Vec::new();
    }
    let old_class = old_lines.iter().find(|line| line.starts_with("class "));
    let new_class = new_lines.iter().find(|line| line.starts_with("class "));
    let mut reasons = std::collections::BTreeSet::new();
    let changed_class_header = match (old_class, new_class) {
        (Some(a), Some(b)) => a != b,
        (None, None) => false,
        _ => true,
    };
    if changed_class_header {
        reasons.insert("类声明变更（父类/接口/修饰符/签名或注解）".to_owned());
    }

    let collect = |lines: &[&str], kind: &str| -> std::collections::BTreeMap<String, String> {
        let mut map = std::collections::BTreeMap::new();
        for line in lines {
            if let Some((line_kind, name, desc)) = split_member(line) {
                if line_kind == kind {
                    map.insert(format!("{name} {desc}"), (*line).to_owned());
                }
            }
        }
        map
    };
    for kind in ["field", "method"] {
        let old_map = collect(&old_lines, kind);
        let new_map = collect(&new_lines, kind);
        for (key, new_line) in &new_map {
            let (name, desc) = key.split_once(' ').unwrap_or((key.as_str(), ""));
            let label = if kind == "method" { pretty_method(name, desc) } else { name.to_owned() };
            match old_map.get(key) {
                None => {
                    reasons.insert(if kind == "method" { format!("新增方法 {label}") } else { format!("新增字段 {label}") });
                }
                Some(old_line) if old_line != new_line => {
                    reasons.insert(if kind == "method" {
                        format!("方法签名变更 {label}（修饰符/异常/签名或注解）")
                    } else {
                        format!("字段变更 {label}（修饰符/常量/签名或注解）")
                    });
                }
                Some(_) => {}
            }
        }
        for (key, _) in &old_map {
            if !new_map.contains_key(key) {
                let (name, desc) = key.split_once(' ').unwrap_or((key.as_str(), ""));
                let label = if kind == "method" { pretty_method(name, desc) } else { name.to_owned() };
                reasons.insert(if kind == "method" { format!("删除方法 {label}") } else { format!("删除字段 {label}") });
            }
        }
    }
    reasons.into_iter().collect()
}

/// 测试用最小 class 生成器：只写常量池、字段与方法签名（无方法体），供跨模块测试构造结构变更样例。
#[cfg(test)]
pub(super) fn test_class(name: &str, fields: &[(&str, &str, u16)], methods: &[(&str, &str, u16)]) -> Vec<u8> {
    let mut cp: Vec<Vec<u8>> = Vec::new();
    fn utf8(cp: &mut Vec<Vec<u8>>, text: &str) -> u16 {
        let mut entry = vec![1u8];
        entry.extend((text.len() as u16).to_be_bytes());
        entry.extend(text.as_bytes());
        cp.push(entry);
        cp.len() as u16
    }
    fn class(cp: &mut Vec<Vec<u8>>, name: &str) -> u16 {
        let name_index = utf8(cp, name);
        let mut entry = vec![7u8];
        entry.extend(name_index.to_be_bytes());
        cp.push(entry);
        cp.len() as u16
    }
    let this_class = class(&mut cp, name);
    let super_class = class(&mut cp, "java/lang/Object");
    let mut field_entries = Vec::new();
    for (field_name, desc, flags) in fields {
        let name_index = utf8(&mut cp, field_name);
        let desc_index = utf8(&mut cp, desc);
        let mut entry = Vec::new();
        entry.extend(flags.to_be_bytes());
        entry.extend(name_index.to_be_bytes());
        entry.extend(desc_index.to_be_bytes());
        entry.extend(0u16.to_be_bytes());
        field_entries.push(entry);
    }
    let mut method_entries = Vec::new();
    for (method_name, desc, flags) in methods {
        let name_index = utf8(&mut cp, method_name);
        let desc_index = utf8(&mut cp, desc);
        let mut entry = Vec::new();
        entry.extend(flags.to_be_bytes());
        entry.extend(name_index.to_be_bytes());
        entry.extend(desc_index.to_be_bytes());
        entry.extend(0u16.to_be_bytes());
        method_entries.push(entry);
    }
    let mut out = Vec::new();
    out.extend(0xCAFE_BABEu32.to_be_bytes());
    out.extend(0u16.to_be_bytes());
    out.extend(52u16.to_be_bytes());
    out.extend(((cp.len() + 1) as u16).to_be_bytes());
    for entry in &cp {
        out.extend(entry);
    }
    out.extend(0x0021u16.to_be_bytes());
    out.extend(this_class.to_be_bytes());
    out.extend(super_class.to_be_bytes());
    out.extend(0u16.to_be_bytes()); // interfaces
    out.extend((field_entries.len() as u16).to_be_bytes());
    for entry in &field_entries {
        out.extend(entry);
    }
    out.extend((method_entries.len() as u16).to_be_bytes());
    for entry in &method_entries {
        out.extend(entry);
    }
    out.extend(0u16.to_be_bytes()); // class attributes
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ClassWriter {
        cp: Vec<Vec<u8>>,
        fields: Vec<Vec<u8>>,
        methods: Vec<Vec<u8>>,
        this_class: u16,
        super_class: u16,
        access: u16,
    }

    impl ClassWriter {
        fn new(name: &str, super_name: &str, access: u16) -> Self {
            let mut writer = ClassWriter { cp: Vec::new(), fields: Vec::new(), methods: Vec::new(), this_class: 0, super_class: 0, access };
            writer.this_class = writer.class(name);
            writer.super_class = writer.class(super_name);
            writer
        }

        fn utf8(&mut self, text: &str) -> u16 {
            let mut entry = vec![1u8];
            entry.extend((text.len() as u16).to_be_bytes());
            entry.extend(text.as_bytes());
            self.cp.push(entry);
            self.cp.len() as u16
        }

        fn class(&mut self, name: &str) -> u16 {
            let name_index = self.utf8(name);
            let mut entry = vec![7u8];
            entry.extend(name_index.to_be_bytes());
            self.cp.push(entry);
            self.cp.len() as u16
        }

        fn add_field(&mut self, name: &str, desc: &str, flags: u16) {
            let name_index = self.utf8(name);
            let desc_index = self.utf8(desc);
            let mut entry = Vec::new();
            entry.extend(flags.to_be_bytes());
            entry.extend(name_index.to_be_bytes());
            entry.extend(desc_index.to_be_bytes());
            entry.extend(0u16.to_be_bytes());
            self.fields.push(entry);
        }

        fn add_method(&mut self, name: &str, desc: &str, flags: u16, code: Option<&[u8]>) {
            let name_index = self.utf8(name);
            let desc_index = self.utf8(desc);
            let mut entry = Vec::new();
            entry.extend(flags.to_be_bytes());
            entry.extend(name_index.to_be_bytes());
            entry.extend(desc_index.to_be_bytes());
            match code {
                None => entry.extend(0u16.to_be_bytes()),
                Some(code) => {
                    let code_index = self.utf8("Code");
                    entry.extend(1u16.to_be_bytes());
                    entry.extend(code_index.to_be_bytes());
                    let attr_len = 12 + code.len();
                    entry.extend((attr_len as u32).to_be_bytes());
                    entry.extend(0u16.to_be_bytes());
                    entry.extend(0u16.to_be_bytes());
                    entry.extend((code.len() as u32).to_be_bytes());
                    entry.extend(code);
                    entry.extend(0u16.to_be_bytes());
                    entry.extend(0u16.to_be_bytes());
                }
            }
            self.methods.push(entry);
        }

        fn finish(self) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend(0xCAFE_BABEu32.to_be_bytes());
            out.extend(0u16.to_be_bytes());
            out.extend(52u16.to_be_bytes());
            out.extend(((self.cp.len() + 1) as u16).to_be_bytes());
            for entry in &self.cp {
                out.extend(entry);
            }
            out.extend(self.access.to_be_bytes());
            out.extend(self.this_class.to_be_bytes());
            out.extend(self.super_class.to_be_bytes());
            out.extend(0u16.to_be_bytes()); // interfaces
            out.extend((self.fields.len() as u16).to_be_bytes());
            for entry in &self.fields {
                out.extend(entry);
            }
            out.extend((self.methods.len() as u16).to_be_bytes());
            for entry in &self.methods {
                out.extend(entry);
            }
            out.extend(0u16.to_be_bytes()); // class attributes
            out
        }
    }

    fn base(code: &[u8]) -> Vec<u8> {
        let mut writer = ClassWriter::new("demo/Foo", "java/lang/Object", 0x0021);
        writer.add_field("value", "I", 0x0002);
        writer.add_method("<init>", "()V", 0x0001, Some(&[0x2a, 0xb7, 0x00, 0x01, 0xb1]));
        writer.add_method("run", "(I)V", 0x0001, Some(code));
        writer.finish()
    }

    #[test]
    fn method_body_change_keeps_abi_identical() {
        let a = class_abi(&base(&[0xb1])).unwrap();
        let b = class_abi(&base(&[0x03, 0x3c, 0xb1])).unwrap();
        assert_eq!(a.text, b.text);
        assert!(describe_changes(&a.text, &b.text).is_empty());
        assert_eq!(a.name, "demo/Foo");
    }

    #[test]
    fn added_and_removed_methods_or_fields_are_structural() {
        let old = class_abi(&base(&[0xb1])).unwrap().text;
        let mut added_method = ClassWriter::new("demo/Foo", "java/lang/Object", 0x0021);
        added_method.add_field("value", "I", 0x0002);
        added_method.add_method("<init>", "()V", 0x0001, Some(&[0x2a, 0xb7, 0x00, 0x01, 0xb1]));
        added_method.add_method("run", "(I)V", 0x0001, Some(&[0xb1]));
        added_method.add_method("effectiveOaPurpose", "(Ljava/lang/String;Z)Ljava/lang/String;", 0x000a, Some(&[0x01, 0xb0]));
        let new_text = class_abi(&added_method.finish()).unwrap().text;
        let reasons = describe_changes(&old, &new_text);
        assert!(reasons.iter().any(|r| r.contains("新增方法 effectiveOaPurpose(java.lang.String,boolean)")), "{reasons:?}");

        let mut added_field = ClassWriter::new("demo/Foo", "java/lang/Object", 0x0021);
        added_field.add_field("value", "I", 0x0002);
        added_field.add_field("bankType", "Ljava/lang/Integer;", 0x0002);
        added_field.add_method("run", "(I)V", 0x0001, Some(&[0xb1]));
        let new_text = class_abi(&added_field.finish()).unwrap().text;
        let reasons = describe_changes(&old, &new_text);
        assert!(reasons.iter().any(|r| r.contains("新增字段 bankType")), "{reasons:?}");
    }

    #[test]
    fn signature_or_flags_change_is_structural() {
        let old = class_abi(&base(&[0xb1])).unwrap().text;
        let mut writer = ClassWriter::new("demo/Foo", "java/lang/Object", 0x0021);
        writer.add_field("value", "I", 0x0002);
        writer.add_method("<init>", "()V", 0x0001, Some(&[0x2a, 0xb7, 0x00, 0x01, 0xb1]));
        writer.add_method("run", "(J)V", 0x0009, Some(&[0xb1]));
        let new_text = class_abi(&writer.finish()).unwrap().text;
        let reasons = describe_changes(&old, &new_text);
        assert!(reasons.iter().any(|r| r.contains("删除方法 run(int)")), "{reasons:?}");
        assert!(reasons.iter().any(|r| r.contains("新增方法 run(long)")), "{reasons:?}");
        // 同一签名修改访问修饰符也要判定为结构变更。
        let mut flags = ClassWriter::new("demo/Foo", "java/lang/Object", 0x0021);
        flags.add_field("value", "I", 0x0002);
        flags.add_method("run", "(I)V", 0x0009, Some(&[0xb1]));
        let changed = describe_changes(&old, &class_abi(&flags.finish()).unwrap().text);
        assert!(changed.iter().any(|r| r.contains("方法签名变更 run(int)")), "{changed:?}");
    }

    #[test]
    fn synthetic_members_do_not_trigger_structural_change() {
        let mut plain = ClassWriter::new("demo/Foo", "java/lang/Object", 0x0021);
        plain.add_field("value", "I", 0x0002);
        plain.add_method("run", "(I)V", 0x0001, Some(&[0xb1]));
        let mut writer = ClassWriter::new("demo/Foo", "java/lang/Object", 0x0021);
        writer.add_field("value", "I", 0x0002);
        // $(assertionsDisabled) 是 synthetic 字段，lambda 方法也是 synthetic。
        writer.add_field("$assertionsDisabled", "Z", 0x1018);
        writer.add_method("run", "(I)V", 0x0001, Some(&[0xb1]));
        writer.add_method("lambda$run$0", "()V", 0x100a, Some(&[0xb1]));
        let with_synthetic = class_abi(&writer.finish()).unwrap().text;
        let plain = class_abi(&plain.finish()).unwrap().text;
        // 方法体变化带来的 lambda 合成方法增减不算用户结构变更。
        assert_eq!(plain, with_synthetic);
    }

    #[test]
    fn invalid_bytes_return_error_instead_of_panicking() {
        assert!(class_abi(&[]).is_err());
        assert!(class_abi(&[0, 1, 2, 3]).is_err());
        let mut bytes = base(&[0xb1]);
        bytes[8] = 0xff; // 破坏常量池计数
        assert!(class_abi(&bytes).is_err());
    }

    #[test]
    fn parses_real_compiled_classes_when_sample_provided() {
        // 可选：用真实业务工程编译产物验证解析兼容性（未设置环境变量时跳过）。
        let Ok(path) = std::env::var("ECHO_ABI_SAMPLE") else { return; };
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("读取真实 class 失败 {path}：{e}"));
        let abi = class_abi(&bytes).unwrap_or_else(|e| panic!("解析真实 class 失败 {path}：{e}"));
        assert!(!abi.name.is_empty() && !abi.text.is_empty());
        assert!(abi.text.lines().next().is_some_and(|line| line.starts_with("class ")));
        println!("REAL_CLASS_OK {} {}", abi.name, abi.text.lines().count());
    }
}
