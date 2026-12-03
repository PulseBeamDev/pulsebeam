uniffi::setup_scaffolding!();

#[derive(uniffi::Enum)]
pub enum ImportedKind {
    FromDependency,
    AnotherChoice,
}
