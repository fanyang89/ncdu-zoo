#[derive(Debug)]
pub struct Node {
    pub name: String,
    pub path: String,
    pub own_bytes: u64,
    pub total_bytes: u64,
    pub total_items: u64,
    pub unreadable_items: u64,
    pub children: Vec<Node>,
}
