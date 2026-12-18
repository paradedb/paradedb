# ActiveSupport 8.1 passes JSON.parse a positional options hash, which json 3 rejects.
gem "json", "< 3"

require "active_record"
require "parade_db"

module RailsSnippetHarness
  database_user = ENV.fetch("PARADEDB_USER", ENV.fetch("USER", "postgres"))
  database_password = ENV.fetch("PARADEDB_PASSWORD", "")
  database_host = ENV.fetch("PARADEDB_HOST", "localhost")
  database_port = ENV.fetch("PARADEDB_PORT", "28819")
  database_name = ENV.fetch("PARADEDB_DATABASE", "postgres")

  credentials = database_user.dup
  credentials << ":#{database_password}" unless database_password.empty?

  DATABASE_URL = "postgresql://#{credentials}@#{database_host}:#{database_port}/#{database_name}"

  class ApplicationRecord < ActiveRecord::Base
    self.abstract_class = true
  end

  class MockItem < ApplicationRecord
    include ParadeDB::Model

    self.table_name = "mock_items"

    has_many :orders,
      class_name: "RailsSnippetHarness::Order",
      foreign_key: :product_id,
      inverse_of: :mock_item
  end

  class MockItemGeo < ApplicationRecord
    include ParadeDB::Model

    self.table_name = "mock_items_geo"
  end

  class MockItemPath < ApplicationRecord
    include ParadeDB::Model

    self.table_name = "mock_items_paths"
  end

  class Order < ApplicationRecord
    include ParadeDB::Model

    self.table_name = "orders"
    self.primary_key = "order_id"

    belongs_to :mock_item,
      class_name: "RailsSnippetHarness::MockItem",
      foreign_key: :product_id,
      inverse_of: :orders
  end

  class ShopSynonym < ApplicationRecord
    self.table_name = "shop_synonyms"
  end

  class Synonym < ApplicationRecord
    self.table_name = "synonyms"
  end

  class DocumentChunk < ApplicationRecord
    include ParadeDB::Model

    self.table_name = "document_chunks"
  end

  module_function

  def establish_connection!
    ActiveRecord::Base.establish_connection(DATABASE_URL)
  end
end

RailsSnippetHarness.establish_connection!

MockItem = RailsSnippetHarness::MockItem
Order = RailsSnippetHarness::Order

ShopSynonym = RailsSnippetHarness::ShopSynonym
Synonym = RailsSnippetHarness::Synonym

MockItemGeo = RailsSnippetHarness::MockItemGeo
MockItemPath = RailsSnippetHarness::MockItemPath
DocumentChunk = RailsSnippetHarness::DocumentChunk
