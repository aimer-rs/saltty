mod counter;

use aimer::*;
use counter::Counter;

// this is the entry point of the app
#[aimer::main]
fn main() {
    AimerApp::start(Counter(2))
}
