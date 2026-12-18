use store::Store;
use tempfile::TempDir;

use super::*;

pub(super) struct TestWorkspace {
    pub(super) directory: TempDir,
    pub(super) root: PathBuf,
    pub(super) db: PathBuf,
    pub(super) workspace: Workspace,
}

impl TestWorkspace {
    pub(super) fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        fs::create_dir(&root).unwrap();
        let db = directory.path().join("state.sqlite3");
        drop(Store::open_workspace(&db, &root).unwrap());
        let workspace = Workspace::open(&db, &root).unwrap();
        Self {
            directory,
            root,
            db,
            workspace,
        }
    }

    pub(super) fn restart(&mut self) {
        self.workspace = Workspace::open(&self.db, &self.root).unwrap();
    }

    pub(super) fn request(&mut self, method: Method, mut input: Value) -> Value {
        if !input.as_object().unwrap().contains_key("op_id") {
            input["op_id"] = uuid().into();
        }
        self.workspace.request(method, input).unwrap()
    }

    pub(super) fn create(&mut self, path: impl AsRef<Path>, text: &str) -> Value {
        self.request(
            Method::DocumentOpen,
            json!({"path":path.as_ref(),"text":text}),
        )
    }

    pub(super) fn read(&self, id: &str) -> DocumentView {
        self.workspace.primary.document(id, None).unwrap()
    }

    pub(super) fn edit(&mut self, id: &str, range: Range<usize>, text: &str) -> Value {
        let base = self.read(id).version;
        self.request(
            Method::DocumentEdit,
            json!({"document_id":id,"base_version":base,
            "edits":[{"start":range.start,"end":range.end,"text":text}]}),
        )
    }

    pub(super) fn export(&mut self) -> Value {
        self.request(Method::WorkspaceExport, json!({}))
    }

    pub(super) fn import(&mut self, envelope: Value) -> Value {
        self.request(Method::WorkspaceImport, json!({"envelope":envelope}))
    }
}
