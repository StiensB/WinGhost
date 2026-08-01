use winghost_config::Config;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundationSurface {
    pub theme_name: String,
    pub background: String,
    pub padding_px: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiRoot {
    Foundation(FoundationSurface),
}

impl UiRoot {
    pub fn from_config(config: &Config) -> Self {
        Self::Foundation(FoundationSurface {
            theme_name: config.theme.name.clone(),
            background: config.theme.background.clone(),
            padding_px: config.layout.padding_px,
        })
    }
}
