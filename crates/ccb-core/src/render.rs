use ccb_proto::message::Message;
use ccb_proto::room::Room;
use serde_json::Value;

/// 按目标房间渲染投递内容；结果只进 `Delivery.rendered_content`，
/// 不改写 canonical `Message.content`。
pub trait Renderer {
    fn render(&self, message: &Message, target_room: &Room) -> Value;
}

/// 默认渲染器：原样使用 canonical 内容。
#[derive(Debug, Default, Clone, Copy)]
pub struct CanonicalRenderer;

impl Renderer for CanonicalRenderer {
    fn render(&self, message: &Message, _target_room: &Room) -> Value {
        message.content.clone()
    }
}
