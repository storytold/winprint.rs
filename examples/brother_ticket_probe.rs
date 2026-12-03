use std::{error::Error, path::Path};
use winprint::printer::{PrinterDevice, WinPdfPrinter};
use winprint::ticket::document::{reader::ParsableXmlDocument, PrintTicketDocument};
use winprint::ticket::{
    Copies, FeatureOptionPackWithPredefined, PredefinedDuplexType, PredefinedMediaName,
    PrintCapabilities, PrintTicket, PrintTicketBuilder,
};

fn summarize(label: &str, ticket: &PrintTicket) -> Result<(usize, usize), Box<dyn Error>> {
    let doc = PrintTicketDocument::parse_from_bytes(ticket.get_xml())?;
    let speeds: Vec<_> = doc
        .features
        .iter()
        .map(|f| &f.name)
        .chain(doc.parameter_inits.iter().map(|p| &p.name))
        .filter(|n| n.local_name == "JobPrintSpeed")
        .collect();
    println!(
        "{label}: features={} JobPrintSpeed={} names={speeds:?}",
        doc.features.len(),
        speeds.len()
    );
    Ok((doc.features.len(), speeds.len()))
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [mode, queue, pdf] = args.as_slice() else {
        return Err("expected mode, queue and fixture".into());
    };
    let device = PrinterDevice::all()?
        .into_iter()
        .find(|d| d.name() == queue)
        .ok_or("missing private test queue")?;
    let caps = PrintCapabilities::fetch(&device)?;
    let base = PrintTicketBuilder::new(&device)?.build()?;
    let (features, speed) = summarize("base", &base)?;
    if mode == "candidate" && (features == 0 || speed != 1) {
        return Err("driver private base missing or duplicated".into());
    }
    let mut builder = PrintTicketBuilder::new(&device)?;
    let media = caps
        .page_media_sizes()
        .find(|m| m.as_predefined_name() == Some(PredefinedMediaName::ISOA4))
        .ok_or("driver does not offer A4")?;
    let duplex = caps
        .duplexes()
        .find(|m| m.as_predefined_name() == Some(PredefinedDuplexType::TwoSidedLongEdge))
        .ok_or("driver does not offer long-edge duplex")?;
    println!("merging media");
    builder.merge(media)?;
    println!("merging duplex");
    builder.merge(duplex)?;
    println!("merging copies");
    builder.merge(Copies(1))?;
    let ticket = builder.build()?;
    let (_, speed) = summarize("final", &ticket)?;
    if mode == "candidate" && speed != 1 {
        return Err("expected one JobPrintSpeed after all three merges".into());
    }
    ticket.to_dev_mode(&device)?;
    println!("driver accepted final DEVMODE conversion");
    WinPdfPrinter::new(device).print_with_progress(Path::new(pdf), ticket, |n, total| {
        println!("page progress {n}/{total}")
    })?;
    println!("native XPS submission completed");
    Ok(())
}
