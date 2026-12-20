use ccb_proto::ids::MergedRoomId;
use ccb_proto::message::{Delivery, Message};
use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

pub const MAX_FILTER_DEPTH: usize = 8;
pub const MAX_FILTER_NODES: usize = 64;
pub const MAX_IN_VALUES: usize = 32;
pub const MAX_CONTAINS_CHARS: usize = 256;
pub const DEFAULT_QUERY_LIMIT: usize = 20;
pub const MAX_QUERY_LIMIT: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum QueryOrder {
    Asc,
    #[default]
    Desc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueryField {
    #[serde(rename = "seq")]
    Seq,
    #[serde(rename = "message_id")]
    MessageId,
    #[serde(rename = "origin_room_id")]
    OriginRoomId,
    #[serde(rename = "speaker")]
    Speaker,
    #[serde(rename = "native_message_id")]
    NativeMessageId,
    #[serde(rename = "reply_to")]
    ReplyTo,
    #[serde(rename = "content.text")]
    ContentText,
}

impl QueryField {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Seq => "seq",
            Self::MessageId => "message_id",
            Self::OriginRoomId => "origin_room_id",
            Self::Speaker => "speaker",
            Self::NativeMessageId => "native_message_id",
            Self::ReplyTo => "reply_to",
            Self::ContentText => "content.text",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum QueryScalar {
    String(String),
    Integer(i64),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum QueryFilter {
    And {
        clauses: Vec<QueryFilter>,
    },
    Or {
        clauses: Vec<QueryFilter>,
    },
    Not {
        clause: Box<QueryFilter>,
    },
    Eq {
        field: QueryField,
        value: QueryScalar,
    },
    Ne {
        field: QueryField,
        value: QueryScalar,
    },
    Gt {
        field: QueryField,
        value: QueryScalar,
    },
    Gte {
        field: QueryField,
        value: QueryScalar,
    },
    Lt {
        field: QueryField,
        value: QueryScalar,
    },
    Lte {
        field: QueryField,
        value: QueryScalar,
    },
    In {
        field: QueryField,
        value: Vec<QueryScalar>,
    },
    Contains {
        field: QueryField,
        value: String,
    },
}

impl<'de> Deserialize<'de> for QueryFilter {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        parse_filter(value).map_err(D::Error::custom)
    }
}

fn parse_filter(value: Value) -> Result<QueryFilter, String> {
    let Value::Object(map) = value else {
        return Err("filter must be an object".into());
    };
    let op = map
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| "filter requires string field \"op\"".to_string())?;
    match op {
        "and" | "or" => {
            expect_keys(&map, &["op", "clauses"])?;
            let clauses_value = map
                .get("clauses")
                .cloned()
                .ok_or_else(|| "and/or filter requires field \"clauses\"".to_string())?;
            let Value::Array(items) = clauses_value else {
                return Err("and/or filter field \"clauses\" must be an array".into());
            };
            let clauses = items
                .into_iter()
                .map(parse_filter)
                .collect::<Result<Vec<_>, _>>()?;
            if op == "and" {
                Ok(QueryFilter::And { clauses })
            } else {
                Ok(QueryFilter::Or { clauses })
            }
        }
        "not" => {
            expect_keys(&map, &["op", "clause"])?;
            let clause = map
                .get("clause")
                .cloned()
                .ok_or_else(|| "not filter requires field \"clause\"".to_string())?;
            Ok(QueryFilter::Not {
                clause: Box::new(parse_filter(clause)?),
            })
        }
        "eq" | "ne" | "gt" | "gte" | "lt" | "lte" | "in" | "contains" => {
            expect_keys(&map, &["op", "field", "value"])?;
            let field_name = map
                .get("field")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{op} filter requires string field \"field\""))?;
            let field = parse_field(field_name)?;
            let value = map
                .get("value")
                .cloned()
                .ok_or_else(|| format!("{op} filter requires field \"value\""))?;
            match op {
                "in" => {
                    let Value::Array(items) = value else {
                        return Err("in filter field \"value\" must be an array".into());
                    };
                    let value = items
                        .into_iter()
                        .map(parse_scalar)
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok(QueryFilter::In { field, value })
                }
                "contains" => {
                    let Value::String(value) = value else {
                        return Err("contains filter field \"value\" must be a string".into());
                    };
                    Ok(QueryFilter::Contains { field, value })
                }
                _ => {
                    let value = parse_scalar(value)?;
                    Ok(match op {
                        "eq" => QueryFilter::Eq { field, value },
                        "ne" => QueryFilter::Ne { field, value },
                        "gt" => QueryFilter::Gt { field, value },
                        "gte" => QueryFilter::Gte { field, value },
                        "lt" => QueryFilter::Lt { field, value },
                        "lte" => QueryFilter::Lte { field, value },
                        _ => unreachable!(),
                    })
                }
            }
        }
        other => Err(format!("unknown filter op {other:?}")),
    }
}

fn expect_keys(map: &Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    if let Some(key) = map.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("unknown filter field {key:?}"));
    }
    Ok(())
}

fn parse_field(name: &str) -> Result<QueryField, String> {
    match name {
        "seq" => Ok(QueryField::Seq),
        "message_id" => Ok(QueryField::MessageId),
        "origin_room_id" => Ok(QueryField::OriginRoomId),
        "speaker" => Ok(QueryField::Speaker),
        "native_message_id" => Ok(QueryField::NativeMessageId),
        "reply_to" => Ok(QueryField::ReplyTo),
        "content.text" => Ok(QueryField::ContentText),
        other => Err(format!("unknown query field {other:?}")),
    }
}

fn parse_scalar(value: Value) -> Result<QueryScalar, String> {
    match value {
        Value::String(text) => Ok(QueryScalar::String(text)),
        Value::Number(number) => number
            .as_i64()
            .map(QueryScalar::Integer)
            .ok_or_else(|| format!("query scalar number {number} must be an integer")),
        other => Err(format!(
            "query scalar must be a string or integer, got {other}"
        )),
    }
}

impl QueryFilter {
    pub fn validate(&self) -> Result<(), String> {
        let mut nodes = 0;
        self.validate_inner(1, &mut nodes)
    }

    fn validate_inner(&self, depth: usize, nodes: &mut usize) -> Result<(), String> {
        if depth > MAX_FILTER_DEPTH {
            return Err(format!("filter depth exceeds {MAX_FILTER_DEPTH}"));
        }
        *nodes += 1;
        if *nodes > MAX_FILTER_NODES {
            return Err(format!("filter node count exceeds {MAX_FILTER_NODES}"));
        }
        match self {
            QueryFilter::And { clauses } | QueryFilter::Or { clauses } => {
                if clauses.is_empty() {
                    return Err("and/or filter requires at least one clause".into());
                }
                for clause in clauses {
                    clause.validate_inner(depth + 1, nodes)?;
                }
                Ok(())
            }
            QueryFilter::Not { clause } => clause.validate_inner(depth + 1, nodes),
            QueryFilter::Eq { field, value } | QueryFilter::Ne { field, value } => {
                validate_scalar_for_field(*field, value)
            }
            QueryFilter::Gt { field, value }
            | QueryFilter::Gte { field, value }
            | QueryFilter::Lt { field, value }
            | QueryFilter::Lte { field, value } => {
                if *field != QueryField::Seq {
                    return Err(format!(
                        "ordering comparison is only supported on field seq, not {}",
                        field.as_str()
                    ));
                }
                if !matches!(value, QueryScalar::Integer(_)) {
                    return Err("field seq requires integer values".into());
                }
                Ok(())
            }
            QueryFilter::In { field, value } => {
                if value.is_empty() {
                    return Err("in filter requires at least one value".into());
                }
                if value.len() > MAX_IN_VALUES {
                    return Err(format!("in filter accepts at most {MAX_IN_VALUES} values"));
                }
                for scalar in value {
                    validate_scalar_for_field(*field, scalar)?;
                }
                Ok(())
            }
            QueryFilter::Contains { field, value } => {
                if *field == QueryField::Seq {
                    return Err("contains is only supported on string fields".into());
                }
                if value.is_empty() {
                    return Err("contains value must not be empty".into());
                }
                if value.chars().count() > MAX_CONTAINS_CHARS {
                    return Err(format!(
                        "contains value exceeds {MAX_CONTAINS_CHARS} characters"
                    ));
                }
                Ok(())
            }
        }
    }
}

fn validate_scalar_for_field(field: QueryField, scalar: &QueryScalar) -> Result<(), String> {
    match (field, scalar) {
        (QueryField::Seq, QueryScalar::Integer(_)) => Ok(()),
        (QueryField::Seq, QueryScalar::String(_)) => {
            Err("field seq requires integer values".into())
        }
        (_, QueryScalar::String(_)) => Ok(()),
        (_, QueryScalar::Integer(_)) => {
            Err(format!("field {} requires string values", field.as_str()))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageQuery {
    pub merged_room_id: MergedRoomId,
    #[serde(default)]
    pub filter: Option<QueryFilter>,
    #[serde(default)]
    pub order: QueryOrder,
    #[serde(default = "default_query_limit")]
    pub limit: usize,
    #[serde(default)]
    pub before_seq: Option<i64>,
    #[serde(default)]
    pub after_seq: Option<i64>,
    #[serde(default)]
    pub include_deliveries: bool,
}

fn default_query_limit() -> usize {
    DEFAULT_QUERY_LIMIT
}

impl MessageQuery {
    pub fn validate(&self) -> Result<(), String> {
        if self.merged_room_id.as_str().trim().is_empty() {
            return Err("merged_room_id must not be empty".into());
        }
        if self.limit == 0 || self.limit > MAX_QUERY_LIMIT {
            return Err(format!(
                "limit must be between 1 and {MAX_QUERY_LIMIT}, got {}",
                self.limit
            ));
        }
        if let (Some(before), Some(after)) = (self.before_seq, self.after_seq)
            && after >= before
        {
            return Err(format!(
                "after_seq ({after}) must be less than before_seq ({before})"
            ));
        }
        if let Some(filter) = &self.filter {
            filter.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageQueryItem {
    pub seq: i64,
    pub message: Message,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deliveries: Option<Vec<Delivery>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageQueryResult {
    pub messages: Vec<MessageQueryItem>,
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_after_seq: Option<i64>,
}

impl MessageQueryResult {
    pub fn finish(messages: Vec<MessageQueryItem>, has_more: bool, order: QueryOrder) -> Self {
        let (next_before_seq, next_after_seq) = if has_more {
            let last_seq = messages.last().map(|item| item.seq);
            match order {
                QueryOrder::Desc => (last_seq, None),
                QueryOrder::Asc => (None, last_seq),
            }
        } else {
            (None, None)
        };
        Self {
            messages,
            has_more,
            next_before_seq,
            next_after_seq,
        }
    }
}
