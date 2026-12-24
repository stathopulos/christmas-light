//! Reads the parts, pads and nets of a `.kicad_pcb` file, which is a text file of nested lists.
//!
//! Only for tests, so anything missing or ambiguous panics with the name of the part.

use std::path::Path;

enum Node {
    Atom(String),
    List(Vec<Node>),
}

impl Node {
    /// The lists inside this one that start with `name`, such as every `(pad ...)`.
    fn lists<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> {
        let items = match self {
            Node::List(items) => items.as_slice(),
            Node::Atom(_) => &[],
        };
        items.iter().filter(move |node| node.atom(0) == Some(name))
    }

    fn atom(&self, index: usize) -> Option<&str> {
        match self {
            Node::List(items) => match items.get(index)? {
                Node::Atom(text) => Some(text),
                Node::List(_) => None,
            },
            Node::Atom(_) => None,
        }
    }

    /// The first value of the list called `name`, or an empty string without one.
    fn value(&self, name: &str) -> String {
        let value = self.lists(name).next().and_then(|node| node.atom(1));
        value.unwrap_or_default().into()
    }
}

fn parse(text: &str) -> Node {
    let mut open = vec![Vec::new()];
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let node = match c {
            '(' => {
                open.push(Vec::new());
                continue;
            }
            ')' => Node::List(open.pop().expect("unbalanced brackets")),
            '"' => {
                let mut atom = String::new();
                loop {
                    match chars.next().expect("unterminated string") {
                        '"' => break,
                        '\\' => atom.extend(chars.next()),
                        c => atom.push(c),
                    }
                }
                Node::Atom(atom)
            }
            c if c.is_whitespace() => continue,
            c => {
                let mut atom = String::from(c);
                while let Some(c) = chars.next_if(|&c| !c.is_whitespace() && !"()\"".contains(c)) {
                    atom.push(c);
                }
                Node::Atom(atom)
            }
        };
        open.last_mut().expect("unbalanced brackets").push(node);
    }
    assert_eq!(open.len(), 1, "unbalanced brackets");
    Node::List(open.remove(0))
}

pub struct Pad {
    /// Pin name from the schematic symbol, such as `IO4` or `DIN`.
    pub pin: String,
    /// Assigned KiCad net name, or `None` if the pad has no net.
    pub net: Option<String>,
}

pub struct Part {
    pub designator: String,
    pub value: String,
    pub part_number: String,
    /// Side of the board, `F.Cu` or `B.Cu`.
    pub layer: String,
    /// Position in mm, seen from the front. `y` grows downwards.
    pub at: (f64, f64),
    pub pads: Vec<Pad>,
}

impl Part {
    fn new(footprint: &Node) -> Self {
        let property = |name| {
            let mut properties = footprint.lists("property");
            let property = properties.find(|node| node.atom(1) == Some(name));
            String::from(property.and_then(|node| node.atom(2)).unwrap_or_default())
        };
        let designator = property("Reference");
        let at = footprint.lists("at").next();
        let mm = |index| at.and_then(|at| at.atom(index)?.parse().ok());
        Self {
            value: property("Value"),
            part_number: property("Manufacturer Part"),
            layer: footprint.value("layer"),
            at: mm(1)
                .zip(mm(2))
                .unwrap_or_else(|| panic!("{designator} has no position")),
            pads: footprint.lists("pad").map(pad).collect(),
            designator,
        }
    }

    /// The net on the pin called `pin`, or `None` if it is unassigned.
    pub fn net_opt(&self, pin: &str) -> Option<&str> {
        let mut nets: Vec<_> = self.pads.iter().filter(|pad| pad.pin == pin).collect();
        nets.dedup_by(|a, b| a.net == b.net);
        match nets[..] {
            [pad] => pad.net.as_deref(),
            _ => panic!("{} has {} nets on {pin}", self.designator, nets.len()),
        }
    }

    /// The assigned net on the pin called `pin`.
    pub fn net(&self, pin: &str) -> &str {
        self.net_opt(pin)
            .unwrap_or_else(|| panic!("{} pin {pin} has no net", self.designator))
    }

    /// The assigned net on the other end of a part with two pads.
    pub fn across(&self, net: &str) -> &str {
        assert!(!net.is_empty(), "empty net in {}::across", self.designator);
        let other = match &self.pads[..] {
            [a, b] if a.net.as_deref() == Some(net) => b.net.as_deref(),
            [a, b] if b.net.as_deref() == Some(net) => a.net.as_deref(),
            _ => panic!("{} is not a two-pad part on {net}", self.designator),
        };
        other.unwrap_or_else(|| {
            panic!(
                "{} has an unassigned pad across from {net}",
                self.designator
            )
        })
    }

    fn ohms(&self) -> f64 {
        let digits = self.value.trim_end_matches(char::is_alphabetic);
        let scale = match &self.value[digits.len()..] {
            "" | "R" => 1.0,
            "k" | "K" => 1e3,
            "M" | "Meg" => 1e6,
            _ => panic!("can't read {} = {:?}", self.designator, self.value),
        };
        let number: Result<f64, _> = digits.parse();
        number.unwrap_or_else(|_| panic!("can't read {} = {:?}", self.designator, self.value))
            * scale
    }
}

fn pad(node: &Node) -> Pad {
    let number = node.atom(1).unwrap_or_default();
    let pin = node.value("pinfunction");
    // KiCad 10 writes `IO4_18` for pin `IO4` on pad 18.
    let name = pin.strip_suffix(&format!("_{number}")).unwrap_or(&pin);
    let net = node.value("net");
    Pad {
        pin: name.into(),
        net: (!net.is_empty()).then_some(net),
    }
}

/// The parts that get assembled. Those marked "do not populate" are left out.
pub struct Pcb {
    parts: Vec<Part>,
}

impl Pcb {
    pub fn read(path: &Path) -> Self {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("can't read {}: {error}", path.display()));
        let file = parse(&text);
        let board = file.lists("kicad_pcb").next().expect("not a KiCad board");
        let fitted = |footprint: &&Node| {
            let attributes = footprint.lists("attr").next();
            !attributes.is_some_and(|attr| (1..).map_while(|i| attr.atom(i)).any(|a| a == "dnp"))
        };
        let footprints = board.lists("footprint").filter(fitted);
        Self {
            parts: footprints.map(Part::new).collect(),
        }
    }

    pub fn part(&self, designator: &str) -> &Part {
        let mut found = self.parts.iter().filter(|p| p.designator == designator);
        match (found.next(), found.next()) {
            (Some(part), None) => part,
            (None, _) => panic!("the board has no {designator}"),
            _ => panic!("the board has several parts called {designator}"),
        }
    }

    /// Every pad on assigned `net`, with its part.
    pub fn pads_on<'a>(&'a self, net: &'a str) -> impl Iterator<Item = (&'a Part, &'a Pad)> {
        assert!(!net.is_empty(), "empty net in Pcb::pads_on");
        let pads = |part: &'a Part| part.pads.iter().map(move |pad| (part, pad));
        self.parts
            .iter()
            .flat_map(pads)
            .filter(move |(_, pad)| pad.net.as_deref() == Some(net))
    }

    /// Resistance of all resistors directly between two nets, in parallel. Infinite without one.
    pub fn ohms_between(&self, a: &str, b: &str) -> f64 {
        let siemens: f64 = self
            .pads_on(a)
            .filter(|(part, _)| part.designator.starts_with('R') && part.across(a) == b)
            .map(|(part, _)| part.ohms().recip())
            .sum();
        siemens.recip()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_pcb(text: &str) -> Pcb {
        let file = parse(text);
        let board = file.lists("kicad_pcb").next().expect("not a KiCad board");
        Pcb {
            parts: board.lists("footprint").map(Part::new).collect(),
        }
    }

    #[test]
    fn unassigned_pads_are_none_and_do_not_match() {
        let pcb = parse_pcb(
            r#"(kicad_pcb
                (footprint "LED" (at 0 0) (layer "F.Cu")
                    (property "Reference" "D1")
                    (pad "1" smd (pinfunction "DOUT"))
                    (pad "2" smd (pinfunction "DIN") (net "")))
                (footprint "R" (at 1 0) (layer "F.Cu")
                    (property "Reference" "R1") (property "Value" "10k")
                    (pad "1" smd (net "A"))
                    (pad "2" smd)))"#,
        );
        assert_eq!(pcb.part("D1").net_opt("DOUT"), None);
        assert_eq!(pcb.part("D1").net_opt("DIN"), None);
        let across = std::panic::catch_unwind(|| pcb.part("R1").across("A"));
        assert!(across.is_err());
        let empty = std::panic::catch_unwind(|| pcb.pads_on("").count());
        assert!(empty.is_err());
    }
}
