//! 通用结构化信息卡片（非交互式）。
//!
//! `card` 是 canonical content 的一种语义段，不绑定具体指令或插件。
//! 生产方提供结构化内容，适配器按自身能力渲染为文本或图片。

use serde::{Deserialize, Serialize};

/// 通用信息卡片。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Card {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub sections: Vec<CardSection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CardSection {
    Text {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        text: String,
    },
    Fields {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        fields: Vec<CardField>,
    },
    List {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        items: Vec<CardItem>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardField {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardItem {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl Card {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            subtitle: None,
            sections: Vec::new(),
            footer: None,
        }
    }

    pub fn subtitle(mut self, subtitle: impl Into<String>) -> Self {
        let value = subtitle.into();
        if !value.trim().is_empty() {
            self.subtitle = Some(value);
        }
        self
    }

    pub fn footer(mut self, footer: impl Into<String>) -> Self {
        let value = footer.into();
        if !value.trim().is_empty() {
            self.footer = Some(value);
        }
        self
    }

    pub fn text_section(
        mut self,
        title: Option<impl Into<String>>,
        text: impl Into<String>,
    ) -> Self {
        self.sections.push(CardSection::Text {
            title: title.map(Into::into),
            text: text.into(),
        });
        self
    }

    pub fn fields(mut self, title: Option<impl Into<String>>, fields: Vec<CardField>) -> Self {
        self.sections.push(CardSection::Fields {
            title: title.map(Into::into),
            fields,
        });
        self
    }

    pub fn list(mut self, title: Option<impl Into<String>>, items: Vec<CardItem>) -> Self {
        self.sections.push(CardSection::List {
            title: title.map(Into::into),
            items,
        });
        self
    }

    /// 校验卡片语义结构，避免空标题或空字段进入投递。
    pub fn validate(&self) -> Result<(), String> {
        if self.title.trim().is_empty() {
            return Err("card title must not be empty".into());
        }
        if self.sections.is_empty() {
            return Err("card must contain at least one section".into());
        }
        for section in &self.sections {
            match section {
                CardSection::Text { text, .. } => {
                    if text.trim().is_empty() {
                        return Err("card text section must not be empty".into());
                    }
                }
                CardSection::Fields { fields, .. } => {
                    if fields.is_empty() {
                        return Err("card fields section must not be empty".into());
                    }
                    if fields
                        .iter()
                        .any(|field| field.label.trim().is_empty() || field.value.trim().is_empty())
                    {
                        return Err("card field label/value must not be empty".into());
                    }
                }
                CardSection::List { items, .. } => {
                    if items.is_empty() {
                        return Err("card list section must not be empty".into());
                    }
                    if items.iter().any(|item| item.title.trim().is_empty()) {
                        return Err("card list item title must not be empty".into());
                    }
                }
            }
        }
        Ok(())
    }

    /// 规范纯文本 fallback：搜索、历史、Agent prompt、只支持文本的适配器共用。
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        out.push_str(self.title.trim());
        if let Some(subtitle) = self
            .subtitle
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            out.push('\n');
            out.push_str(subtitle);
        }
        for section in &self.sections {
            out.push_str("\n\n");
            match section {
                CardSection::Text { title, text } => {
                    if let Some(title) = title.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                        out.push('[');
                        out.push_str(title);
                        out.push_str("]\n");
                    }
                    out.push_str(text.trim());
                }
                CardSection::Fields { title, fields } => {
                    if let Some(title) = title.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                        out.push('[');
                        out.push_str(title);
                        out.push_str("]\n");
                    }
                    for (index, field) in fields.iter().enumerate() {
                        if index > 0 {
                            out.push('\n');
                        }
                        out.push_str(field.label.trim());
                        out.push_str("：");
                        out.push_str(field.value.trim());
                    }
                }
                CardSection::List { title, items } => {
                    if let Some(title) = title.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                        out.push('[');
                        out.push_str(title);
                        out.push_str("]\n");
                    }
                    for (index, item) in items.iter().enumerate() {
                        if index > 0 {
                            out.push('\n');
                        }
                        out.push_str("- ");
                        out.push_str(item.title.trim());
                        if let Some(description) = item
                            .description
                            .as_deref()
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                        {
                            out.push('：');
                            out.push_str(description);
                        }
                    }
                }
            }
        }
        if let Some(footer) = self
            .footer
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            out.push_str("\n\n");
            out.push_str(footer);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Card {
        Card::new("权限管理帮助")
            .subtitle("官方权限插件")
            .fields(
                Some("当前上下文"),
                vec![
                    CardField {
                        label: "当前房间".into(),
                        value: "qq:group/1".into(),
                    },
                    CardField {
                        label: "当前 merged room".into(),
                        value: "standard".into(),
                    },
                ],
            )
            .list(
                Some("指令"),
                vec![CardItem {
                    title: "/perm help".into(),
                    description: Some("显示本帮助".into()),
                }],
            )
            .footer("管理权限需要 m 或 system_admin")
    }

    #[test]
    fn validates_and_renders_plain_text() {
        let card = sample();
        card.validate().unwrap();
        assert_eq!(
            card.plain_text(),
            "权限管理帮助\n官方权限插件\n\n[当前上下文]\n当前房间：qq:group/1\n当前 merged room：standard\n\n[指令]\n- /perm help：显示本帮助\n\n管理权限需要 m 或 system_admin"
        );
    }

    #[test]
    fn rejects_empty_title_or_sections() {
        let mut card = sample();
        card.title = " ".into();
        assert!(card.validate().is_err());
        card = sample();
        card.sections.clear();
        assert!(card.validate().is_err());
    }
}
