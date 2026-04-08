#[derive(Debug, Clone, PartialEq)]
pub struct EffectNode {
    pub id: String,
    pub title: String,
    pub node_type: String,
    pub config: HttpEffectConfig,
    pub discoverable: bool,
    pub x: f64,
    pub y: f64,
}

impl EffectNode {
    pub fn new(id: String, title: String) -> Self {
        Self {
            id,
            title,
            node_type: "http".to_string(),
            config: HttpEffectConfig::default(),
            discoverable: false,
            x: 0.0,
            y: 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HttpEffectConfig {
    pub tool_name: String,
    pub tool_description: String,
    pub url: String,
    pub method: String,
    pub headers: String,
    pub payload_template: String,
}

impl Default for HttpEffectConfig {
    fn default() -> Self {
        Self {
            tool_name: String::new(),
            tool_description: String::new(),
            url: String::new(),
            method: "POST".to_string(),
            headers: "{}".to_string(),
            payload_template: String::new(),
        }
    }
}
