use custom_error::custom_error;

pub mod insee;
pub mod local;
mod pg_tls;

custom_error! { pub Error
    InseeError { source: insee::error::InseeTokenError } = "{source}",
}

#[derive(Clone)]
pub struct ConnectorsBuilders {
    local: local::ConnectorBuilder,
    insee: Option<insee::ConnectorBuilder>,
}

#[derive(Clone)]
pub struct Connectors {
    pub local: local::Connector,
    pub insee: Option<insee::Connector>,
}

impl ConnectorsBuilders {
    pub fn new(migration_mode: local::MigrationMode) -> Self {
        ConnectorsBuilders {
            local: local::ConnectorBuilder::new(migration_mode),
            insee: insee::ConnectorBuilder::new(),
        }
    }

    pub fn create(&self) -> Connectors {
        Connectors {
            local: self.local.create(),
            insee: None,
        }
    }

    pub fn create_with_insee(&self) -> Result<Connectors, Error> {
        Ok(Connectors {
            local: self.local.create(),
            insee: match self.insee.as_ref() {
                Some(insee_builder) => Some(insee_builder.create()?),
                None => None,
            },
        })
    }
}
