# ActiveSupport 8.1 passes JSON.parse a positional options hash, which json 3 rejects.
gem "json", "< 3"

require "active_record"
require "parade_db"

require "prism"

ActiveRecord::Base.establish_connection(ENV.fetch("DATABASE_URL"))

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

require_relative "verify/fixtures/mock_item"

# Evaluate each console expression, including multiple queries in one block.
path = ARGV.fetch(0)
source = File.read(path)
context = binding
statements = Prism.parse(source).value.statements.body
statements.each_with_index do |statement, index|
  first = statement.location.start_offset
  last = statements[index + 1]&.location&.start_offset || source.bytesize
  result = eval(source.byteslice(first...last), context, path, statement.location.start_line)
  result.load if result.is_a?(ActiveRecord::Relation) && statement.is_a?(Prism::CallNode)
end
