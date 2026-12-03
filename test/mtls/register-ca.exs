# Tell a development NervesHub to trust the rig's device CA, and to create a
# device the first time a certificate it signed connects.
#
#   cd nerves_hub_web
#   mix run /path/to/test/mtls/register-ca.exs /path/to/tmp/mtls/seed/device-ca.pem
#
# Uses the first organization and its first product, which on a seeded
# development database is all there is to choose from. Running it twice is
# harmless.

alias NervesHub.Accounts.Org
alias NervesHub.Devices.CACertificates
alias NervesHub.Products.Product
alias NervesHub.Repo

import Ecto.Query

[path] = System.argv()

certificate = path |> File.read!() |> X509.Certificate.from_pem!()
ski = NervesHub.Certificate.get_ski(certificate)

org = Repo.one!(from(o in Org, order_by: o.id, limit: 1))
product = Repo.one!(from(p in Product, where: p.org_id == ^org.id, order_by: p.id, limit: 1))

{not_before, not_after} = NervesHub.Certificate.get_validity(certificate)

if CACertificates.known_ca_ski?(ski) do
  IO.puts("already registered")
else
  {:ok, ca} =
    CACertificates.create_ca_certificate(org, %{
      serial: NervesHub.Certificate.get_serial_number(certificate),
      aki: NervesHub.Certificate.get_aki(certificate),
      ski: ski,
      not_before: not_before,
      not_after: not_after,
      der: X509.Certificate.to_der(certificate),
      description: "nerves-hub-link-agent mTLS rig",
      check_expiration: true,
      # Just-in-time provisioning: a certificate from this CA that NervesHub
      # has not seen before becomes a new device of this product.
      jitp: %{
        product_id: product.id,
        tags: ["mtls-rig"],
        description: "created by the mTLS rig"
      }
    })

  IO.puts("registered CA #{ca.serial} for org #{org.name}, product #{product.name}")
end
