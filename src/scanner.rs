use std::collections::{HashMap, VecDeque};

use anyhow::{Result, anyhow};
use futures::{StreamExt, stream::FuturesUnordered};
use zookeeper_client::Client;

#[derive(Debug)]
pub struct Node {
    pub name: String,
    pub path: String,
    pub own_bytes: u64,
    pub total_bytes: u64,
    pub total_nodes: u64,
    pub unreadable_nodes: u64,
    pub children: Vec<Node>,
}

#[derive(Debug)]
struct RawNode {
    own_bytes: u64,
    unreadable: bool,
    children: Vec<String>,
}

pub async fn scan(client: &Client, root_path: &str, concurrency: usize) -> Result<Node> {
    let mut queued = VecDeque::from([root_path.to_owned()]);
    let mut requests = FuturesUnordered::new();
    let mut nodes = HashMap::new();

    loop {
        while requests.len() < concurrency {
            let Some(path) = queued.pop_front() else {
                break;
            };
            let client = client.clone();
            requests.push(async move {
                let result = client.get_children(&path).await;
                (path, result)
            });
        }

        let Some((path, result)) = requests.next().await else {
            break;
        };

        match result {
            Ok((child_names, stat)) => {
                let children = child_names
                    .into_iter()
                    .map(|name| join_path(&path, &name))
                    .collect::<Vec<_>>();
                queued.extend(children.iter().cloned());
                nodes.insert(
                    path,
                    RawNode {
                        own_bytes: stat.data_length.max(0) as u64,
                        unreadable: false,
                        children,
                    },
                );
            }
            Err(error) if path == root_path => return Err(anyhow!(error)),
            Err(_) => {
                nodes.insert(
                    path,
                    RawNode {
                        own_bytes: 0,
                        unreadable: true,
                        children: vec![],
                    },
                );
            }
        }
    }

    build_tree(root_path, &mut nodes)
}

fn build_tree(path: &str, nodes: &mut HashMap<String, RawNode>) -> Result<Node> {
    let raw = nodes
        .remove(path)
        .ok_or_else(|| anyhow!("scan result is missing {path}"))?;
    let mut children = raw
        .children
        .iter()
        .map(|child| build_tree(child, nodes))
        .collect::<Result<Vec<_>>>()?;
    children.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| a.name.cmp(&b.name))
    });

    Ok(Node {
        name: node_name(path),
        path: path.to_owned(),
        own_bytes: raw.own_bytes,
        total_bytes: raw.own_bytes + children.iter().map(|child| child.total_bytes).sum::<u64>(),
        total_nodes: 1 + children.iter().map(|child| child.total_nodes).sum::<u64>(),
        unreadable_nodes: u64::from(raw.unreadable)
            + children
                .iter()
                .map(|child| child.unreadable_nodes)
                .sum::<u64>(),
        children,
    })
}

fn join_path(parent: &str, child: &str) -> String {
    if parent == "/" {
        format!("/{child}")
    } else {
        format!("{parent}/{child}")
    }
}

fn node_name(path: &str) -> String {
    path.rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("/")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_and_sorts_subtrees() {
        let mut nodes = HashMap::from([
            (
                "/".to_owned(),
                RawNode {
                    own_bytes: 3,
                    unreadable: false,
                    children: vec!["/small".to_owned(), "/large".to_owned()],
                },
            ),
            (
                "/small".to_owned(),
                RawNode {
                    own_bytes: 4,
                    unreadable: false,
                    children: vec![],
                },
            ),
            (
                "/large".to_owned(),
                RawNode {
                    own_bytes: 5,
                    unreadable: false,
                    children: vec!["/large/child".to_owned()],
                },
            ),
            (
                "/large/child".to_owned(),
                RawNode {
                    own_bytes: 7,
                    unreadable: true,
                    children: vec![],
                },
            ),
        ]);

        let root = build_tree("/", &mut nodes).unwrap();
        assert_eq!(root.total_bytes, 19);
        assert_eq!(root.total_nodes, 4);
        assert_eq!(root.unreadable_nodes, 1);
        assert_eq!(root.children[0].name, "large");
        assert_eq!(root.children[0].total_bytes, 12);
    }

    #[test]
    fn joins_root_and_nested_paths() {
        assert_eq!(join_path("/", "a"), "/a");
        assert_eq!(join_path("/a", "b"), "/a/b");
    }
}
